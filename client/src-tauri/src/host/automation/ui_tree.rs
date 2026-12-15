//! 跨平台轻量级原生 UI 语义树抓取（`airhand_ui_tree`，替代 `cua-driver` 的 AX / UIA 能力）。
//!
//! * **macOS**：`ApplicationServices` Accessibility C FFI（`AXUIElementCreateApplication` + 逐节点
//!   `AXUIElementSetMessagingTimeout(0.3s)` + 1200ms 硬时间预算），支持精确匹配 `CGWindowID` 或默认前台焦点窗口，
//!   严格检查 `AXRole` 与 `AXSubrole == "AXSecureTextField"`（判定失败则 fail-closed 绝不读取 `AXValue`），
//!   将全局 Quartz 逻辑点坐标减去目标显示器原点后按各轴物理像素比换算到显示器像素坐标；
//! * **Windows**：独立无窗口 **MTA** 工作线程（`COINIT_MULTITHREADED` + 单飞有界通道 + `IUIAutomation2::SetTransactionTimeout(800)`
//!   + 1500ms 硬时间预算），仅在 `desktop::user_desktop()` 普通用户桌面上运行，fail-closed 检查 `CurrentIsPassword()`
//!   绝不读取密码框值，将物理屏幕坐标换算到目标显示器相对像素坐标。

use airhand_proto::session::{DisplayInfo, UiNode, UiTreeReply, UiTreeRequest};

const MAX_STR_CHARS: usize = 120;
const MAX_TOTAL_BYTES: usize = 256 * 1024;
const MAX_VISITED: usize = 1500;

fn error_reply(req_id: u32, msg: impl Into<String>) -> UiTreeReply {
    UiTreeReply {
        req_id,
        window_title: String::new(),
        process_name: String::new(),
        window_hwnd: 0,
        display: 0,
        display_width: 0,
        display_height: 0,
        nodes: Vec::new(),
        truncated: false,
        error: Some(msg.into()),
    }
}

pub(crate) fn sanitize_text(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    trimmed
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_STR_CHARS)
        .collect()
}

pub(crate) fn is_interactive_role(role: &str) -> bool {
    matches!(
        role,
        "button"
            | "textfield"
            | "textarea"
            | "checkbox"
            | "radio"
            | "tab"
            | "menuitem"
            | "link"
            | "combobox"
            | "list_item"
            | "tree_item"
            | "slider"
            | "switch"
            | "hyperlink"
            | "split_button"
            | "menu_bar_item"
            | "data_item"
    )
}

pub(crate) fn matches_query(role: &str, name: &str, value: Option<&str>, query: Option<&str>) -> bool {
    let Some(q) = query.map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty()) else {
        return true;
    };
    role.to_lowercase().contains(&q)
        || name.to_lowercase().contains(&q)
        || value.is_some_and(|v| v.to_lowercase().contains(&q))
}

/// 将屏幕全局物理像素矩形匹配到归属显示器并转换为显示器相对物理像素坐标。
pub(crate) fn map_global_rect_to_display(
    displays: &[DisplayInfo],
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
) -> Option<(u8, u32, u32, i32, i32, u32, u32)> {
    if right <= left || bottom <= top || displays.is_empty() {
        return None;
    }
    let cx = left + (right - left) / 2;
    let cy = top + (bottom - top) / 2;
    let disp = displays
        .iter()
        .find(|d| {
            cx >= d.x
                && cx < d.x.saturating_add(d.width as i32)
                && cy >= d.y
                && cy < d.y.saturating_add(d.height as i32)
        })
        .or_else(|| displays.iter().find(|d| d.primary))
        .or_else(|| displays.first())?;
    let rx0 = (left - disp.x).clamp(0, disp.width as i32);
    let ry0 = (top - disp.y).clamp(0, disp.height as i32);
    let rx1 = (right - disp.x).clamp(0, disp.width as i32);
    let ry1 = (bottom - disp.y).clamp(0, disp.height as i32);
    if rx1 <= rx0 || ry1 <= ry0 {
        return None;
    }
    Some((
        disp.index,
        disp.width,
        disp.height,
        rx0,
        ry0,
        (rx1 - rx0) as u32,
        (ry1 - ry0) as u32,
    ))
}

fn approx_node_bytes(n: &UiNode) -> usize {
    64 + n.role.len() + n.name.len() + n.value.as_ref().map_or(0, String::len)
}

/// 抓取被控端当前前景窗口（或指定 `hwnd`）的轻量原生 UI 语义树。
pub fn query(req: &UiTreeRequest, displays: &[DisplayInfo]) -> UiTreeReply {
    let status = super::desktop_state::query(0, 0, u64::MAX);
    if status.locked {
        return error_reply(req.req_id, "desktop is locked");
    }
    #[cfg(target_os = "macos")]
    {
        platform::query_macos(req, displays)
    }
    #[cfg(windows)]
    {
        platform::query_windows(req, displays)
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = displays;
        error_reply(req.req_id, "UI semantic tree is unsupported on this platform")
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::collections::VecDeque;
    use std::ffi::c_void;
    use std::time::{Duration, Instant};

    use airhand_proto::session::{
        DisplayInfo, MAX_UI_DEPTH, MAX_UI_NODES, UiNode, UiTreeReply, UiTreeRequest,
    };
    use objc2_app_kit::NSWorkspace;
    use objc2_core_foundation::{CGPoint, CGRect, CGSize};
    use objc2_core_graphics::CGDisplayBounds;

    use super::{
        MAX_TOTAL_BYTES, MAX_VISITED, approx_node_bytes, error_reply, is_interactive_role,
        matches_query, sanitize_text,
    };

    type AXUIElementRef = *const c_void;
    type CFTypeRef = *const c_void;
    type CFStringRef = *const c_void;
    type CFArrayRef = *const c_void;
    type AXError = i32;

    const K_AX_ERROR_SUCCESS: AXError = 0;
    const K_AX_ERROR_ATTR_UNSUPPORTED: AXError = -25205;
    const K_AX_ERROR_NO_VALUE: AXError = -25212;
    const K_AX_VALUE_CGPOINT: u32 = 1;
    const K_AX_VALUE_CGSIZE: u32 = 2;
    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXIsProcessTrusted() -> u8;
        fn AXUIElementCreateApplication(pid: i32) -> AXUIElementRef;
        fn AXUIElementCopyAttributeValue(
            element: AXUIElementRef,
            attribute: CFStringRef,
            value: *mut CFTypeRef,
        ) -> AXError;
        fn AXUIElementSetMessagingTimeout(element: AXUIElementRef, timeout_in_seconds: f32) -> AXError;
        fn AXValueGetValue(value: CFTypeRef, value_type: u32, value_ptr: *mut c_void) -> bool;
        fn _AXUIElementGetWindow(element: AXUIElementRef, wid: *mut u32) -> AXError;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(cf: CFTypeRef);
        fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
        fn CFGetTypeID(cf: CFTypeRef) -> usize;
        fn CFStringGetTypeID() -> usize;
        fn CFBooleanGetTypeID() -> usize;
        fn CFBooleanGetValue(b: CFTypeRef) -> u8;
        fn CFArrayGetTypeID() -> usize;
        fn CFArrayGetCount(arr: CFArrayRef) -> isize;
        fn CFArrayGetValueAtIndex(arr: CFArrayRef, idx: isize) -> CFTypeRef;
        fn CFStringCreateWithBytes(
            alloc: *const c_void,
            bytes: *const u8,
            num_bytes: isize,
            encoding: u32,
            is_external: u8,
        ) -> CFStringRef;
        fn CFStringGetLength(s: CFStringRef) -> isize;
        fn CFStringGetMaximumSizeForEncoding(length: isize, encoding: u32) -> isize;
        fn CFStringGetCString(
            s: CFStringRef,
            buffer: *mut std::ffi::c_char,
            buffer_size: isize,
            encoding: u32,
        ) -> u8;
    }

    struct CfOwned(CFTypeRef);

    impl Drop for CfOwned {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { CFRelease(self.0) };
            }
        }
    }

    fn cf_str(s: &str) -> CfOwned {
        let ptr = unsafe {
            CFStringCreateWithBytes(
                std::ptr::null(),
                s.as_ptr(),
                s.len() as isize,
                K_CF_STRING_ENCODING_UTF8,
                0,
            )
        };
        CfOwned(ptr)
    }

    fn cf_to_string(v: CFTypeRef) -> Option<String> {
        if v.is_null() || unsafe { CFGetTypeID(v) != CFStringGetTypeID() } {
            return None;
        }
        let len = unsafe { CFStringGetLength(v) };
        let max_sz = unsafe { CFStringGetMaximumSizeForEncoding(len, K_CF_STRING_ENCODING_UTF8) } + 1;
        if max_sz <= 0 || max_sz > 65536 {
            return None;
        }
        let mut buf = vec![0u8; max_sz as usize];
        let ok = unsafe {
            CFStringGetCString(
                v,
                buf.as_mut_ptr().cast::<std::ffi::c_char>(),
                max_sz,
                K_CF_STRING_ENCODING_UTF8,
            )
        };
        if ok == 0 {
            return None;
        }
        let nul = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        Some(String::from_utf8_lossy(&buf[..nul]).into_owned())
    }

    fn copy_attr_checked(elem: AXUIElementRef, attr: &str) -> Result<Option<CfOwned>, AXError> {
        let key = cf_str(attr);
        if key.0.is_null() {
            return Err(-25200);
        }
        let mut out: CFTypeRef = std::ptr::null();
        let err = unsafe { AXUIElementCopyAttributeValue(elem, key.0, &mut out) };
        if err == K_AX_ERROR_SUCCESS && !out.is_null() {
            Ok(Some(CfOwned(out)))
        } else if err == K_AX_ERROR_ATTR_UNSUPPORTED || err == K_AX_ERROR_NO_VALUE {
            Ok(None)
        } else {
            Err(err)
        }
    }

    fn copy_attr(elem: AXUIElementRef, attr: &str) -> Option<CfOwned> {
        copy_attr_checked(elem, attr).ok().flatten()
    }

    fn attr_string(elem: AXUIElementRef, attr: &str) -> Option<String> {
        let val = copy_attr(elem, attr)?;
        cf_to_string(val.0)
    }

    fn attr_bool(elem: AXUIElementRef, attr: &str) -> Option<bool> {
        let val = copy_attr(elem, attr)?;
        if unsafe { CFGetTypeID(val.0) == CFBooleanGetTypeID() } {
            Some(unsafe { CFBooleanGetValue(val.0) != 0 })
        } else {
            None
        }
    }

    fn attr_rect(elem: AXUIElementRef) -> Option<CGRect> {
        let pos_v = copy_attr(elem, "AXPosition")?;
        let sz_v = copy_attr(elem, "AXSize")?;
        let mut pt = CGPoint::new(0.0, 0.0);
        let mut sz = CGSize::new(0.0, 0.0);
        let ok_p = unsafe { AXValueGetValue(pos_v.0, K_AX_VALUE_CGPOINT, (&raw mut pt).cast()) };
        let ok_s = unsafe { AXValueGetValue(sz_v.0, K_AX_VALUE_CGSIZE, (&raw mut sz).cast()) };
        if ok_p && ok_s && sz.width > 0.0 && sz.height > 0.0 {
            Some(CGRect::new(pt, sz))
        } else {
            None
        }
    }

    fn normalize_ax_role(role: &str) -> &'static str {
        match role {
            "AXButton" | "AXPopUpButton" | "AXMenuButton" => "button",
            "AXTextField" | "AXSearchField" => "textfield",
            "AXTextArea" => "textarea",
            "AXCheckBox" => "checkbox",
            "AXRadioButton" => "radio",
            "AXTab" | "AXTabGroup" => "tab",
            "AXMenuItem" | "AXMenuBarItem" => "menuitem",
            "AXLink" => "link",
            "AXComboBox" => "combobox",
            "AXRow" | "AXCell" => "list_item",
            "AXSlider" => "slider",
            "AXStaticText" => "text",
            "AXWindow" => "window",
            "AXGroup" | "AXScrollArea" | "AXToolbar" => "group",
            _ => "other",
        }
    }

    struct DisplayGeom {
        index: u8,
        origin_x: f64,
        origin_y: f64,
        pt_w: f64,
        pt_h: f64,
        px_w: u32,
        px_h: u32,
    }

    fn collect_display_geoms(_displays: &[DisplayInfo]) -> Vec<DisplayGeom> {
        // 严格复用 host::macos::displays() 的排序、镜像去重与 0..N 索引，确保与协议 DisplayInfo 1:1 对齐
        crate::host::macos::displays()
            .into_iter()
            .enumerate()
            .filter(|(_, d)| d.points_w > 0.0 && d.points_h > 0.0)
            .map(|(i, d)| DisplayGeom {
                index: i as u8,
                origin_x: d.x,
                origin_y: d.y,
                pt_w: d.points_w,
                pt_h: d.points_h,
                px_w: d.width.max(1),
                px_h: d.height.max(1),
            })
            .collect()
    }

    fn map_ax_rect(geoms: &[DisplayGeom], r: CGRect) -> Option<(u8, u32, u32, i32, i32, u32, u32)> {
        let cx = r.origin.x + r.size.width * 0.5;
        let cy = r.origin.y + r.size.height * 0.5;
        let g = geoms
            .iter()
            .find(|g| {
                cx >= g.origin_x
                    && cx < g.origin_x + g.pt_w
                    && cy >= g.origin_y
                    && cy < g.origin_y + g.pt_h
            })
            .or_else(|| geoms.first())?;
        let sx = f64::from(g.px_w) / g.pt_w;
        let sy = f64::from(g.px_h) / g.pt_h;
        let x0 = ((r.origin.x - g.origin_x) * sx).round() as i32;
        let y0 = ((r.origin.y - g.origin_y) * sy).round() as i32;
        let x1 = ((r.origin.x + r.size.width - g.origin_x) * sx).round() as i32;
        let y1 = ((r.origin.y + r.size.height - g.origin_y) * sy).round() as i32;
        let cx0 = x0.clamp(0, g.px_w as i32);
        let cy0 = y0.clamp(0, g.px_h as i32);
        let cx1 = x1.clamp(0, g.px_w as i32);
        let cy1 = y1.clamp(0, g.px_h as i32);
        if cx1 <= cx0 || cy1 <= cy0 {
            return None;
        }
        Some((
            g.index,
            g.px_w,
            g.px_h,
            cx0,
            cy0,
            (cx1 - cx0) as u32,
            (cy1 - cy0) as u32,
        ))
    }

    fn find_target_app_and_window(req_hwnd: Option<u64>) -> Result<(CfOwned, String, u64), String> {
        let mut target_pid: Option<i32> = None;
        let mut target_proc = String::new();

        if let Some(wid) = req_hwnd {
            let (wins, _) = crate::host::automation::windows_ui::list();
            if let Some(w) = wins.into_iter().find(|w| w.hwnd == wid) {
                target_pid = Some(w.pid as i32);
                target_proc = w.process_name;
            } else {
                return Err(format!(
                    "target macOS window {wid} not found (closed or hidden)"
                ));
            }
        }

        let pid = if let Some(p) = target_pid {
            p
        } else {
            let ws = NSWorkspace::sharedWorkspace();
            let app = ws
                .frontmostApplication()
                .ok_or_else(|| "no frontmost macOS application".to_string())?;
            if let Some(name) = app.localizedName() {
                target_proc = name.to_string();
            }
            app.processIdentifier()
        };

        let app_ax = CfOwned(unsafe { AXUIElementCreateApplication(pid) });
        if app_ax.0.is_null() {
            return Err("AXUIElementCreateApplication failed".into());
        }
        unsafe { AXUIElementSetMessagingTimeout(app_ax.0, 0.35) };

        // 若显式指定了 CGWindowID，严格要求在 AXWindows 中精确匹配 `_AXUIElementGetWindow`（绝不静默回退到其他窗口）
        if let Some(want_wid) = req_hwnd {
            if let Some(arr) = copy_attr(app_ax.0, "AXWindows")
                && unsafe { CFGetTypeID(arr.0) == CFArrayGetTypeID() }
            {
                let count = unsafe { CFArrayGetCount(arr.0) };
                for i in 0..count {
                    let item = unsafe { CFArrayGetValueAtIndex(arr.0, i) };
                    if item.is_null() {
                        continue;
                    }
                    let mut got_wid = 0u32;
                    if unsafe { _AXUIElementGetWindow(item, &mut got_wid) } == K_AX_ERROR_SUCCESS
                        && u64::from(got_wid) == want_wid
                    {
                        unsafe { CFRetain(item) };
                        return Ok((CfOwned(item), target_proc, want_wid));
                    }
                }
            }
            return Err(format!(
                "target macOS window {want_wid} is not exposed in application AXWindows"
            ));
        }

        // 默认取前台焦点窗口（回退 AXMainWindow）
        let win = copy_attr(app_ax.0, "AXFocusedWindow")
            .or_else(|| copy_attr(app_ax.0, "AXMainWindow"))
            .ok_or_else(|| "target macOS application exposes no focused AXWindow".to_string())?;
        let mut got_wid = 0u32;
        let _ = unsafe { _AXUIElementGetWindow(win.0, &mut got_wid) };
        Ok((win, target_proc, u64::from(got_wid)))
    }

    pub(super) fn query_macos(req: &UiTreeRequest, displays: &[DisplayInfo]) -> UiTreeReply {
        if unsafe { AXIsProcessTrusted() } == 0 {
            return error_reply(req.req_id, "macOS Accessibility permission not granted");
        }
        let geoms = collect_display_geoms(displays);
        let (root_win, process_name, window_hwnd) = match find_target_app_and_window(req.hwnd) {
            Ok(v) => v,
            Err(e) => return error_reply(req.req_id, e),
        };
        unsafe { AXUIElementSetMessagingTimeout(root_win.0, 0.3) };
        let window_title = sanitize_text(&attr_string(root_win.0, "AXTitle").unwrap_or_default());

        let (root_disp, root_dw, root_dh) = attr_rect(root_win.0)
            .and_then(|r| map_ax_rect(&geoms, r))
            .map(|(d, dw, dh, ..)| (d, dw, dh))
            .unwrap_or_else(|| {
                geoms
                    .first()
                    .map(|g| (g.index, g.px_w, g.px_h))
                    .unwrap_or((0, 0, 0))
            });

        let max_nodes = req.max_nodes.clamp(1, MAX_UI_NODES) as usize;
        let max_depth = req.max_depth.clamp(1, MAX_UI_DEPTH);
        let deadline = Instant::now() + Duration::from_millis(1200);

        let mut queue: VecDeque<(CfOwned, Option<u32>, u8)> = VecDeque::new();
        unsafe { CFRetain(root_win.0) };
        queue.push_back((CfOwned(root_win.0), None, 0));

        let mut nodes: Vec<UiNode> = Vec::new();
        let mut visited = 0usize;
        let mut total_bytes = 0usize;
        let mut truncated = false;
        let mut next_id = 1u32;

        while let Some((elem, parent_id, depth)) = queue.pop_front() {
            if Instant::now() >= deadline || visited >= MAX_VISITED || nodes.len() >= max_nodes {
                truncated = true;
                break;
            }
            visited += 1;
            unsafe { AXUIElementSetMessagingTimeout(elem.0, 0.25) };

            let raw_role = attr_string(elem.0, "AXRole");
            let role_known = raw_role.is_some();
            let raw_role_str = raw_role.as_deref().unwrap_or("");
            let subrole_checked = copy_attr_checked(elem.0, "AXSubrole");
            let subrole_ipc_failed = subrole_checked.is_err();
            let subrole = subrole_checked
                .ok()
                .flatten()
                .and_then(|v| cf_to_string(v.0));
            let norm_role = normalize_ax_role(raw_role_str);

            // 严格 fail-closed 密码字段判定：AXSecureTextField 位于 AXSubrole；
            // 任何角色读取失败，或文本类控件查询 AXSubrole 超时/IPC 失败均禁止读取 AXValue
            let is_text_input = matches!(
                raw_role_str,
                "AXTextField" | "AXSecureTextField" | "AXComboBox" | "AXTextArea"
            );
            let is_password = !role_known
                || raw_role_str == "AXSecureTextField"
                || subrole.as_deref() == Some("AXSecureTextField")
                || (is_text_input && subrole_ipc_failed);

            let mut cur_node_id = parent_id;
            if let Some(rect) = attr_rect(elem.0)
                && let Some((disp, _, _, x, y, w, h)) = map_ax_rect(&geoms, rect)
                && disp == root_disp
            {
                let name = sanitize_text(
                    &attr_string(elem.0, "AXTitle")
                        .filter(|s| !s.trim().is_empty())
                        .or_else(|| attr_string(elem.0, "AXDescription"))
                        .or_else(|| attr_string(elem.0, "AXPlaceholderValue"))
                        .unwrap_or_default(),
                );
                let value = if is_password {
                    None
                } else {
                    attr_string(elem.0, "AXValue")
                        .map(|s| sanitize_text(&s))
                        .filter(|s| !s.is_empty())
                };
                let enabled = attr_bool(elem.0, "AXEnabled").unwrap_or(true);
                let focused = attr_bool(elem.0, "AXFocused").unwrap_or(false);
                let selected = attr_bool(elem.0, "AXSelected").unwrap_or(false);

                let keep = (!req.interactive_only
                    || is_interactive_role(norm_role)
                    || (norm_role == "text" && !name.is_empty()))
                    && matches_query(norm_role, &name, value.as_deref(), req.query.as_deref());

                if keep && (!name.is_empty() || value.is_some() || is_interactive_role(norm_role)) {
                    let node = UiNode {
                        id: next_id,
                        parent_id,
                        role: norm_role.into(),
                        name,
                        value,
                        x,
                        y,
                        width: w,
                        height: h,
                        enabled,
                        focused,
                        selected,
                    };
                    let nb = approx_node_bytes(&node);
                    if total_bytes + nb > MAX_TOTAL_BYTES {
                        truncated = true;
                        break;
                    }
                    total_bytes += nb;
                    cur_node_id = Some(next_id);
                    next_id += 1;
                    nodes.push(node);
                }
            }

            if depth < max_depth
                && let Some(children) = copy_attr(elem.0, "AXChildren")
                && unsafe { CFGetTypeID(children.0) == CFArrayGetTypeID() }
            {
                let count = unsafe { CFArrayGetCount(children.0) }.min(96);
                for i in 0..count {
                    let ch = unsafe { CFArrayGetValueAtIndex(children.0, i) };
                    if !ch.is_null() {
                        unsafe { CFRetain(ch) };
                        queue.push_back((CfOwned(ch), cur_node_id, depth + 1));
                    }
                }
            }
        }

        UiTreeReply {
            req_id: req.req_id,
            window_title,
            process_name,
            window_hwnd,
            display: root_disp,
            display_width: root_dw,
            display_height: root_dh,
            nodes,
            truncated,
            error: None,
        }
    }
}

#[cfg(windows)]
mod platform {
    use std::collections::VecDeque;
    use std::sync::{LazyLock, Mutex, mpsc};
    use std::time::{Duration, Instant};

    use airhand_proto::session::{
        DisplayInfo, MAX_UI_DEPTH, MAX_UI_NODES, UiNode, UiTreeReply, UiTreeRequest,
    };
    use windows::Win32::Foundation::{HWND, RECT};
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize,
    };
    use windows::Win32::UI::Accessibility::{
        CUIAutomation, IUIAutomation, IUIAutomation2, IUIAutomationElement,
        IUIAutomationValuePattern, UIA_ButtonControlTypeId, UIA_CheckBoxControlTypeId,
        UIA_ComboBoxControlTypeId, UIA_DataItemControlTypeId, UIA_EditControlTypeId,
        UIA_HyperlinkControlTypeId, UIA_ListItemControlTypeId, UIA_MenuBarControlTypeId,
        UIA_MenuItemControlTypeId, UIA_RadioButtonControlTypeId, UIA_SliderControlTypeId,
        UIA_SplitButtonControlTypeId, UIA_TabItemControlTypeId, UIA_TextControlTypeId,
        UIA_TreeItemControlTypeId, UIA_ValuePatternId, UIA_WindowControlTypeId,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible,
    };
    use windows::core::Interface;

    use super::{
        MAX_TOTAL_BYTES, MAX_VISITED, approx_node_bytes, error_reply, is_interactive_role,
        map_global_rect_to_display, matches_query, sanitize_text,
    };
    use crate::host::desktop;

    struct Job {
        req: UiTreeRequest,
        displays: Vec<DisplayInfo>,
        reply: mpsc::SyncSender<UiTreeReply>,
    }

    // 微软官方文档要求 UIA 运行在独立无窗口 MTA 线程，这里采用单飞有界队列（容量 1）防拥堵。
    static UIA_WORKER: LazyLock<Mutex<Option<mpsc::SyncSender<Job>>>> =
        LazyLock::new(|| Mutex::new(None));

    fn ensure_worker() -> Result<mpsc::SyncSender<Job>, String> {
        let mut guard = UIA_WORKER.lock().unwrap();
        if let Some(tx) = guard.as_ref() {
            return Ok(tx.clone());
        }
        let (tx, rx) = mpsc::sync_channel::<Job>(1);
        std::thread::Builder::new()
            .name("airhand-uia-mta".into())
            .spawn(move || run_mta_worker(rx))
            .map_err(|e| format!("spawn UIA MTA worker failed: {e}"))?;
        *guard = Some(tx.clone());
        Ok(tx)
    }

    fn normalize_uia_role(ct: i32) -> &'static str {
        if ct == UIA_ButtonControlTypeId.0 {
            "button"
        } else if ct == UIA_EditControlTypeId.0 {
            "textfield"
        } else if ct == UIA_CheckBoxControlTypeId.0 {
            "checkbox"
        } else if ct == UIA_RadioButtonControlTypeId.0 {
            "radio"
        } else if ct == UIA_TabItemControlTypeId.0 {
            "tab"
        } else if ct == UIA_MenuItemControlTypeId.0 {
            "menuitem"
        } else if ct == UIA_MenuBarControlTypeId.0 {
            "menu_bar_item"
        } else if ct == UIA_HyperlinkControlTypeId.0 {
            "link"
        } else if ct == UIA_ComboBoxControlTypeId.0 {
            "combobox"
        } else if ct == UIA_ListItemControlTypeId.0 {
            "list_item"
        } else if ct == UIA_TreeItemControlTypeId.0 {
            "tree_item"
        } else if ct == UIA_DataItemControlTypeId.0 {
            "data_item"
        } else if ct == UIA_SliderControlTypeId.0 {
            "slider"
        } else if ct == UIA_SplitButtonControlTypeId.0 {
            "split_button"
        } else if ct == UIA_TextControlTypeId.0 {
            "text"
        } else if ct == UIA_WindowControlTypeId.0 {
            "window"
        } else {
            "other"
        }
    }

    fn run_mta_worker(rx: mpsc::Receiver<Job>) {
        crate::host::dpi_aware(|| unsafe {
            let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
            let auto: Option<IUIAutomation> =
                CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok();
            if let Some(ref a) = auto
                && let Ok(a2) = a.cast::<IUIAutomation2>()
            {
                // 默认 UIA 事务超时为 20 秒；收窄到 800ms 防止卡死窗口拖垮工作线程。
                let _ = a2.SetTransactionTimeout(800);
            }

            while let Ok(job) = rx.recv() {
                let rep = match &auto {
                    Some(a) => execute_uia(a, &job.req, &job.displays),
                    None => error_reply(job.req.req_id, "Windows IUIAutomation unavailable"),
                };
                let _ = job.reply.send(rep);
            }

            drop(auto);
            if com_ok {
                CoUninitialize();
            }
        });
    }

    unsafe fn execute_uia(
        auto: &IUIAutomation,
        req: &UiTreeRequest,
        displays: &[DisplayInfo],
    ) -> UiTreeReply {
        if !desktop::user_desktop() {
            return error_reply(req.req_id, "desktop is locked or not on Default user desktop");
        }
        let hwnd = match req.hwnd {
            Some(h) if h != 0 => HWND(h as *mut _),
            _ => unsafe { GetForegroundWindow() },
        };
        if hwnd.0.is_null() || !unsafe { IsWindowVisible(hwnd).as_bool() } {
            return error_reply(req.req_id, "no visible target window");
        }

        let mut title_buf = [0u16; 256];
        let tlen = unsafe { GetWindowTextW(hwnd, &mut title_buf) } as usize;
        let window_title =
            sanitize_text(&String::from_utf16_lossy(&title_buf[..tlen.min(title_buf.len())]));

        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        let process_name = if pid != 0 {
            format!("pid:{pid}")
        } else {
            String::new()
        };

        let root = match unsafe { auto.ElementFromHandle(hwnd) } {
            Ok(el) => el,
            Err(e) => return error_reply(req.req_id, format!("UIA ElementFromHandle failed: {e}")),
        };
        let walker = match unsafe { auto.ControlViewWalker() } {
            Ok(w) => w,
            Err(e) => return error_reply(req.req_id, format!("UIA ControlViewWalker failed: {e}")),
        };

        let root_rect = unsafe { root.CurrentBoundingRectangle() }.unwrap_or(RECT::default());
        let (root_disp, root_dw, root_dh) =
            map_global_rect_to_display(displays, root_rect.left, root_rect.top, root_rect.right, root_rect.bottom)
                .map(|(d, dw, dh, ..)| (d, dw, dh))
                .unwrap_or_else(|| {
                    displays
                        .first()
                        .map(|d| (d.index, d.width, d.height))
                        .unwrap_or((0, 0, 0))
                });

        let max_nodes = req.max_nodes.clamp(1, MAX_UI_NODES) as usize;
        let max_depth = req.max_depth.clamp(1, MAX_UI_DEPTH);
        let deadline = Instant::now() + Duration::from_millis(1400);

        let mut queue: VecDeque<(IUIAutomationElement, Option<u32>, u8)> = VecDeque::new();
        queue.push_back((root, None, 0));

        let mut nodes = Vec::new();
        let mut visited = 0usize;
        let mut total_bytes = 0usize;
        let mut truncated = false;
        let mut next_id = 1u32;

        while let Some((elem, parent_id, depth)) = queue.pop_front() {
            if Instant::now() >= deadline || visited >= MAX_VISITED || nodes.len() >= max_nodes {
                truncated = true;
                break;
            }
            visited += 1;

            let ct = unsafe { elem.CurrentControlType() }.map(|c| c.0).unwrap_or(0);
            let norm_role = normalize_uia_role(ct);
            // fail-closed：CurrentIsPassword 读取失败或为 true 一律禁止读取 ValuePattern
            let is_password = unsafe { elem.CurrentIsPassword() }
                .map(|b| b.as_bool())
                .unwrap_or(true);

            let mut cur_node_id = parent_id;
            if let Ok(r) = unsafe { elem.CurrentBoundingRectangle() }
                && let Some((disp, _, _, x, y, w, h)) =
                    map_global_rect_to_display(displays, r.left, r.top, r.right, r.bottom)
                && disp == root_disp
            {
                let name = unsafe { elem.CurrentName() }
                    .ok()
                    .map(|b| sanitize_text(&b.to_string()))
                    .unwrap_or_default();
                let value = if is_password {
                    None
                } else {
                    unsafe { elem.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) }
                        .ok()
                        .and_then(|vp| unsafe { vp.CurrentValue() }.ok())
                        .map(|b| sanitize_text(&b.to_string()))
                        .filter(|s| !s.is_empty())
                };
                let enabled = unsafe { elem.CurrentIsEnabled() }
                    .map(|b| b.as_bool())
                    .unwrap_or(true);
                let focused = unsafe { elem.CurrentHasKeyboardFocus() }
                    .map(|b| b.as_bool())
                    .unwrap_or(false);

                let keep = (!req.interactive_only
                    || is_interactive_role(norm_role)
                    || (norm_role == "text" && !name.is_empty()))
                    && matches_query(norm_role, &name, value.as_deref(), req.query.as_deref());

                if keep && (!name.is_empty() || value.is_some() || is_interactive_role(norm_role)) {
                    let node = UiNode {
                        id: next_id,
                        parent_id,
                        role: norm_role.into(),
                        name,
                        value,
                        x,
                        y,
                        width: w,
                        height: h,
                        enabled,
                        focused,
                        selected: false,
                    };
                    let nb = approx_node_bytes(&node);
                    if total_bytes + nb > MAX_TOTAL_BYTES {
                        truncated = true;
                        break;
                    }
                    total_bytes += nb;
                    cur_node_id = Some(next_id);
                    next_id += 1;
                    nodes.push(node);
                }
            }

            if depth < max_depth {
                let mut child = unsafe { walker.GetFirstChildElement(&elem) }.ok();
                let mut count = 0usize;
                while let Some(c) = child {
                    if count >= 96 || Instant::now() >= deadline {
                        break;
                    }
                    let next = unsafe { walker.GetNextSiblingElement(&c) }.ok();
                    queue.push_back((c, cur_node_id, depth + 1));
                    child = next;
                    count += 1;
                }
            }
        }

        UiTreeReply {
            req_id: req.req_id,
            window_title,
            process_name,
            window_hwnd: hwnd.0 as usize as u64,
            display: root_disp,
            display_width: root_dw,
            display_height: root_dh,
            nodes,
            truncated,
            error: None,
        }
    }

    pub(super) fn query_windows(req: &UiTreeRequest, displays: &[DisplayInfo]) -> UiTreeReply {
        let tx = match ensure_worker() {
            Ok(tx) => tx,
            Err(e) => return error_reply(req.req_id, e),
        };
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if tx
            .try_send(Job {
                req: req.clone(),
                displays: displays.to_vec(),
                reply: reply_tx,
            })
            .is_err()
        {
            return error_reply(req.req_id, "Windows UIA worker is busy");
        }
        reply_rx
            .recv_timeout(Duration::from_millis(2000))
            .unwrap_or_else(|_| error_reply(req.req_id, "Windows UIA query timed out"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_global_rect_across_multi_display_and_sanitizes_text() {
        let displays = vec![
            DisplayInfo {
                index: 0,
                name: "Primary".into(),
                x: 0,
                y: 0,
                width: 3840,
                height: 2160,
                primary: true,
            },
            DisplayInfo {
                index: 1,
                name: "Right".into(),
                x: 3840,
                y: 0,
                width: 1920,
                height: 1080,
                primary: false,
            },
        ];
        let m = map_global_rect_to_display(&displays, 3940, 100, 4140, 160).unwrap();
        assert_eq!(m, (1, 1920, 1080, 100, 100, 200, 60));
        assert_eq!(sanitize_text("  Hello\nWorld\t "), "Hello World");
        assert!(matches_query("button", "Send", None, Some("send")));
        assert!(!matches_query("textfield", "Password", None, Some("secret")));
    }
}
