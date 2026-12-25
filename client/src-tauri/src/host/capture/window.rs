//! Windows Graphics Capture 按 HWND 采集，不能用显示器截图裁剪：窗口被遮住时会把别的程序传出去。
//! 窗口句柄只留在本机。每一次选择都有独立的采集源、关闭通知和首帧状态。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use airhand_proto::session::{AppWindow, ApplicationState};
use anyhow::{Context, Result, ensure};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat};
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Direct3D11::{D3D11_BOX, D3D11_TEXTURE2D_DESC, ID3D11Texture2D};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIDevice, IDXGIFactory1};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GA_ROOT, GWL_EXSTYLE, GetAncestor, GetForegroundWindow, GetShellWindow,
    GetWindowDisplayAffinity, GetWindowLongW, GetWindowPlacement, GetWindowRect, GetWindowTextW,
    GetWindowThreadProcessId, IsIconic, IsWindowVisible, SW_RESTORE, SetForegroundWindow,
    ShowWindowAsync, WINDOWPLACEMENT, WS_EX_TOOLWINDOW, WindowFromPoint,
};
use windows::core::{BOOL, IInspectable, Interface, factory};

use super::dxgi::{self, D3dSource, GpuFrame, Rotation};
use super::{CaptureUpdate, Capturer, FramePool};
use crate::host::{desktop, dpi_aware};

struct Runtime;

impl Runtime {
    fn init() -> Result<Self> {
        unsafe { RoInitialize(RO_INIT_MULTITHREADED)? };
        Ok(Self)
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        unsafe { RoUninitialize() };
    }
}

/// 直接在当前进程检测 Windows Graphics Capture 可用性（供非服务普通用户进程和 `--wgc-helper` 使用）。
pub(crate) fn supported_direct() -> bool {
    let Ok(_runtime) = Runtime::init() else {
        return false;
    };
    GraphicsCaptureSession::IsSupported().unwrap_or(false)
        && factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().is_ok()
}

/// Windows 10 1903 (Build 18362)+ 才具备 Windows Graphics Capture。
pub(crate) fn supported() -> bool {
    if crate::winsvc::is_agent() {
        // 服务被控端以 NT AUTHORITY\SYSTEM 运行：Windows 10/11 的 WinRT CaptureService
        // 按登录用户 LUID 隔离，在 SYSTEM 主令牌下调用 GraphicsCaptureSession::IsSupported()
        // 会返回 ERROR_SERVICE_DOES_NOT_EXIST。实际采集时由 winsvc::wgc 以当前登录用户
        // 令牌按需拉起 --wgc-helper；握手阶段仅核验 OS 版本，确保锁屏态可正常进入 Locked。
        static AGENT_SUPPORTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        return *AGENT_SUPPORTED.get_or_init(|| {
            matches!(
                crate::host::privacy::windows::windows_version(),
                Some((major, build)) if major > 10 || (major == 10 && build >= 18362)
            )
        });
    }
    supported_direct()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Window {
    handle: usize,
    pid: u32,
    tid: u32,
}

impl Window {
    pub(crate) fn from_parts(handle: usize, pid: u32, tid: u32) -> Self {
        Self { handle, pid, tid }
    }

    pub(crate) fn parts(self) -> (usize, u32, u32) {
        (self.handle, self.pid, self.tid)
    }

    fn hwnd(self) -> HWND {
        HWND(self.handle as *mut _)
    }

    pub(crate) fn identify(hwnd: HWND) -> Self {
        let mut pid = 0;
        let tid = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        Self {
            handle: hwnd.0 as usize,
            pid,
            tid,
        }
    }

    pub(crate) fn identify_raw(handle: usize) -> Self {
        Self::identify(HWND(handle as *mut _))
    }

    fn visible(self) -> bool {
        let hwnd = self.hwnd();
        unsafe {
            let mut cloaked = 0u32;
            let mut affinity = 0u32;
            self.pid != 0
                && Self::identify(hwnd) == self
                && IsWindowVisible(hwnd).as_bool()
                && hwnd != GetShellWindow()
                && GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 == 0
                && DwmGetWindowAttribute(
                    hwnd,
                    DWMWA_CLOAKED,
                    (&raw mut cloaked).cast(),
                    size_of::<u32>() as u32,
                )
                .is_ok()
                && cloaked == 0
                && (GetWindowDisplayAffinity(hwnd, &mut affinity).is_err() || affinity == 0)
        }
    }

    /// WGC 给的是可见边框，不包括 GetWindowRect 的透明缩放边缘。
    fn bounds(self) -> Option<RECT> {
        let mut r = RECT::default();
        unsafe {
            if DwmGetWindowAttribute(
                self.hwnd(),
                DWMWA_EXTENDED_FRAME_BOUNDS,
                (&raw mut r).cast(),
                size_of::<RECT>() as u32,
            )
            .is_err()
            {
                GetWindowRect(self.hwnd(), &mut r).ok()?;
            }
        }
        (r.right > r.left && r.bottom > r.top).then_some(r)
    }

    pub(crate) fn describe(self, id: u32) -> Option<AppWindow> {
        if !self.visible() {
            return None;
        }
        // 最多 96 × 160 个 UTF-16 码元，最坏情况下 UTF-8 编码后也放得进 64 KiB 控制帧。
        let mut title = [0u16; 161];
        let n = unsafe { GetWindowTextW(self.hwnd(), &mut title) };
        let title = String::from_utf16_lossy(&title[..n as usize])
            .trim()
            .to_owned();
        if title.is_empty() {
            return None;
        }
        // 最小化窗口的 GetWindowRect/DWM 边界是屏幕外 160×28 假标题块；取还原后的正常矩形。
        let r = if unsafe { IsIconic(self.hwnd()).as_bool() } {
            let mut wp = WINDOWPLACEMENT {
                length: size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            unsafe { GetWindowPlacement(self.hwnd(), &mut wp) }
                .ok()
                .map(|()| wp.rcNormalPosition)
                .filter(|r| r.right > r.left && r.bottom > r.top)
                .or_else(|| self.bounds())?
        } else {
            self.bounds()?
        };
        let raw_dpi = unsafe { GetDpiForWindow(self.hwnd()) };
        let dpi = if raw_dpi == 0 { 96 } else { raw_dpi };
        let scale_percent =
            Some(((f64::from(dpi) / 96.0) * 100.0).round().clamp(50.0, 500.0) as u16);
        Some(AppWindow {
            id,
            title,
            width: r.right.abs_diff(r.left),
            height: r.bottom.abs_diff(r.top),
            scale_percent,
            first_seq: None,
        })
    }

    fn state(self) -> ApplicationState {
        unsafe {
            if IsIconic(self.hwnd()).as_bool() {
                ApplicationState::Minimized
            } else if GetForegroundWindow() == self.hwnd() && IsWindowEnabled(self.hwnd()).as_bool()
            {
                ApplicationState::Active
            } else {
                ApplicationState::Inactive
            }
        }
    }
}

/// EnumWindows 按 Z 序排列。只在已认证的应用会话主动列出窗口时读标题。
pub(crate) fn list() -> Vec<(Window, AppWindow)> {
    unsafe extern "system" fn visit(hwnd: HWND, param: LPARAM) -> BOOL {
        let list = unsafe { &mut *(param.0 as *mut Vec<(Window, AppWindow)>) };
        let window = Window::identify(hwnd);
        // 避免对自己的 GUI 线程做同步 GetWindowTextW（也不提供本机控制台）。
        if window.pid != std::process::id()
            && let Some(info) = window.describe(0)
        {
            list.push((window, info));
        }
        (list.len() < 96).into()
    }
    dpi_aware(|| {
        let mut list = Vec::new();
        if desktop::user_desktop() {
            // EnumWindows 是同步的，回调不保留指针。达到上限提前停止也会返回 false。
            let _ = unsafe { EnumWindows(Some(visit), LPARAM(&raw mut list as isize)) };
        }
        list
    })
}

pub(crate) struct Target {
    pub(crate) source: u64,
    pub(crate) window: Window,
    pub(crate) id: u32,
    ready: AtomicBool,
    closed: AtomicBool,
    failed: AtomicBool,
}

impl Target {
    pub(crate) fn new(window: Window, id: u32) -> Arc<Self> {
        Arc::new(Self {
            source: super::next_source(),
            window,
            id,
            ready: false.into(),
            closed: false.into(),
            failed: false.into(),
        })
    }

    pub(super) fn fail(&self) {
        self.failed.store(true, Ordering::Release);
    }

    pub(crate) fn ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    pub(crate) fn mark_ready(&self) {
        self.ready.store(true, Ordering::Release);
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub(crate) fn mark_closed(&self) {
        self.closed.store(true, Ordering::Release);
    }

    pub(crate) fn state(&self) -> ApplicationState {
        if !desktop::user_desktop() {
            ApplicationState::Locked
        } else if self.closed.load(Ordering::Acquire) || !self.window.visible() {
            ApplicationState::Closed
        } else if self.failed.load(Ordering::Acquire) {
            ApplicationState::Failed
        } else {
            self.window.state()
        }
    }

    /// 仅在用户明确选择、还原或重新激活时尝试，不持续抢占前台。
    pub(crate) fn activate(&self) {
        match self.state() {
            ApplicationState::Minimized => unsafe {
                let _ = ShowWindowAsync(self.window.hwnd(), SW_RESTORE);
            },
            ApplicationState::Inactive => unsafe {
                let _ = SetForegroundWindow(self.window.hwnd());
            },
            _ => {}
        }
    }

    /// 在注入线程上实时换算。遮挡、跨出显示器、落在透明区域时不能点到别的程序。
    pub(crate) fn point(&self, x: f32, y: f32) -> Option<POINT> {
        if !x.is_finite() || !y.is_finite() {
            return None;
        }
        let r = self.window.bounds()?;
        let pixel = |start: i32, end: i32, v: f32| {
            start + ((end - start - 1) as f32 * v.clamp(0., 1.)).round() as i32
        };
        let pt = POINT {
            x: pixel(r.left, r.right, x),
            y: pixel(r.top, r.bottom, y),
        };
        let root = unsafe { GetAncestor(WindowFromPoint(pt), GA_ROOT) };
        (root == self.window.hwnd()).then_some(pt)
    }
}

const FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;

pub(super) fn open_capturer(target: Arc<Target>) -> Result<Box<dyn Capturer>> {
    if crate::winsvc::is_agent() {
        Ok(Box::new(crate::winsvc::wgc::BridgedWindowCapture::open(
            target,
        )?))
    } else {
        Ok(Box::new(WindowCapture::open(target)?))
    }
}

pub(crate) struct WindowCapture {
    target: Arc<Target>,
    item: GraphicsCaptureItem,
    stream: CaptureStream,
    device: IDirect3DDevice,
    source: Arc<D3dSource>,
    size: SizeInt32,
    closed_token: i64,
    resized: bool,
    _runtime: Runtime,
}

impl WindowCapture {
    pub(crate) fn open(target: Arc<Target>) -> Result<Self> {
        let runtime = Runtime::init()?;
        let factory = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        ensure!(
            desktop::user_desktop() && target.window.visible(),
            "window is unavailable"
        );
        let item: GraphicsCaptureItem = unsafe { factory.CreateForWindow(target.window.hwnd())? };
        let raw_size = item.Size()?;
        // 最小化窗口在 WGC 中可能暂报 (0, 0)；先用占位尺寸初始化，还原后由 next() 自动 Recreate。
        let size = if (raw_size.Width <= 0 || raw_size.Height <= 0)
            && target.state() == ApplicationState::Minimized
        {
            SizeInt32 {
                Width: 64,
                Height: 64,
            }
        } else {
            check_size(raw_size)?;
            raw_size
        };
        let dxgi: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };
        let adapter = unsafe { dxgi.EnumAdapters1(0)? };
        let (device, ctx, _) = dxgi::create_device(&adapter)?;
        let source = Arc::new(D3dSource::new(device, ctx)?);
        let device: IDirect3DDevice = unsafe {
            CreateDirect3D11DeviceFromDXGIDevice(&source.device().cast::<IDXGIDevice>()?)?.cast()?
        };
        let closed = target.clone();
        let closed_token =
            item.Closed(&TypedEventHandler::<_, IInspectable>::new(move |_, _| {
                closed.closed.store(true, Ordering::Release);
                Ok(())
            }))?;
        let stream = CaptureStream::start(&device, &item, size)?;
        Ok(Self {
            target,
            item,
            stream,
            device,
            source,
            size,
            closed_token,
            resized: false,
            _runtime: runtime,
        })
    }
}

struct CaptureStream {
    session: GraphicsCaptureSession,
    pool: Direct3D11CaptureFramePool,
    arrived: mpsc::Receiver<()>,
    frame_token: i64,
}

impl CaptureStream {
    fn start(
        device: &IDirect3DDevice,
        item: &GraphicsCaptureItem,
        size: SizeInt32,
    ) -> Result<Self> {
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(device, FORMAT, 2, size)?;
        let (tx, arrived) = mpsc::sync_channel(2);
        let frame_token =
            pool.FrameArrived(&TypedEventHandler::<_, IInspectable>::new(move |_, _| {
                let _ = tx.try_send(());
                Ok(())
            }))?;
        let session = pool.CreateCaptureSession(item)?;
        // 保留系统的采集边框。光标由控制端本地显示。
        let _ = session.SetIsCursorCaptureEnabled(false);
        let stream = Self {
            session,
            pool,
            arrived,
            frame_token,
        };
        stream.session.StartCapture().context("StartCapture")?;
        Ok(stream)
    }
}

pub(crate) fn check_size(size: SizeInt32) -> Result<()> {
    ensure!(
        (1..=16384).contains(&size.Width)
            && (1..=16384).contains(&size.Height)
            && size.Width * size.Height <= 8192 * 4320,
        "invalid window dimensions"
    );
    Ok(())
}

impl Capturer for WindowCapture {
    fn next(&mut self, timeout: Duration, pool: &mut FramePool, _: bool) -> Result<CaptureUpdate> {
        if self.stream.arrived.recv_timeout(timeout).is_err() {
            // 静止的窗口可能只在调整大小时更新那一帧（它被旧纹理截断了），
            // Recreate 之后不再更新。只在这种情况下重启同一 item 的采集，得到完整首帧。
            if self.resized {
                self.resized = false;
                self.stream = CaptureStream::start(&self.device, &self.item, self.size)?;
            }
            return Ok(CaptureUpdate::default());
        }
        // 事件可能合并，也可能在 Recreate 之后才到。只取最新帧。
        let Ok(mut frame) = self.stream.pool.TryGetNextFrame() else {
            return Ok(CaptureUpdate::default());
        };
        if self.stream.arrived.try_recv().is_ok()
            && let Ok(new) = self.stream.pool.TryGetNextFrame()
        {
            frame = new;
        }
        let size = frame.ContentSize()?;
        let state = self.target.state();
        if size.Width <= 0 || size.Height <= 0 || state == ApplicationState::Minimized {
            return Ok(CaptureUpdate::default());
        }
        ensure!(
            matches!(state, ApplicationState::Active | ApplicationState::Inactive),
            "window is unavailable"
        );
        if size != self.size {
            check_size(size)?;
            frame.Close()?;
            self.stream.pool.Recreate(&self.device, FORMAT, 2, size)?;
            self.size = size;
            self.resized = true;
            return Ok(CaptureUpdate::default());
        }
        let (w, h) = (size.Width as u32, size.Height as u32);
        let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
        let tex: ID3D11Texture2D = unsafe { access.GetInterface()? };
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { tex.GetDesc(&mut desc) };
        if desc.Width < w || desc.Height < h {
            frame.Close()?;
            self.stream.pool.Recreate(&self.device, FORMAT, 2, size)?;
            self.resized = true;
            return Ok(CaptureUpdate::default());
        }
        let mut output = pool.checkout_with(w, h, |f| {
            Arc::ptr_eq(f.d3d(), &self.source) && f.texture_size() == (w, h)
        });
        let f = Arc::get_mut(&mut output).expect("checked out");
        if f.gpu.is_none() {
            f.gpu = Some(GpuFrame::new(self.source.clone(), w, h, Rotation::None)?);
        }
        let dst = f.gpu.as_ref().unwrap().texture();
        unsafe {
            if (desc.Width, desc.Height) == (w, h) {
                self.source.context().CopyResource(dst, &tex);
            } else {
                let region = D3D11_BOX {
                    left: 0,
                    top: 0,
                    front: 0,
                    right: w,
                    bottom: h,
                    back: 1,
                };
                self.source
                    .context()
                    .CopySubresourceRegion(dst, 0, 0, 0, 0, &tex, 0, Some(&region));
            }
            // 在 frame 归还 DWM 帧池前立即提交 GPU 拷贝命令，避免纹理被覆写撕裂。
            self.source.context().Flush();
        };
        pool.keep(&output);
        self.resized = false;
        self.target.ready.store(true, Ordering::Release);
        Ok(CaptureUpdate {
            frame: Some(output),
            ..Default::default()
        })
    }
}

impl Drop for WindowCapture {
    fn drop(&mut self) {
        let _ = self.item.RemoveClosed(self.closed_token);
    }
}

impl Drop for CaptureStream {
    fn drop(&mut self) {
        let _ = self.pool.RemoveFrameArrived(self.frame_token);
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use windows::Win32::Graphics::Gdi::UpdateWindow;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, DispatchMessageW, HWND_TOP, MSG, PM_REMOVE, PeekMessageW,
        SWP_NOACTIVATE, SetWindowPos, WINDOW_STYLE, WS_EX_NOACTIVATE, WS_POPUP, WS_VISIBLE,
    };
    use windows::core::w;

    #[test]
    fn capture_dimensions_are_bounded_before_allocating() {
        let valid = |w, h| {
            check_size(SizeInt32 {
                Width: w,
                Height: h,
            })
            .is_ok()
        };
        assert!(valid(801, 603));
        assert!(valid(3840, 2160));
        assert!(!valid(-1, 600));
        assert!(!valid(800, 0));
        assert!(!valid(16384, 16384));
        assert!(!valid(i32::MAX, i32::MAX));
    }

    struct TestWindow(HWND);
    impl TestWindow {
        fn new(style: u32) -> Self {
            unsafe {
                let hwnd = CreateWindowExW(
                    WS_EX_NOACTIVATE,
                    w!("STATIC"),
                    w!("Airhand capture test"),
                    WS_POPUP | WS_VISIBLE | WINDOW_STYLE(style | 0x100), // SS_NOTIFY：接受鼠标命中
                    50,
                    50,
                    320,
                    240,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap();
                let _ = UpdateWindow(hwnd);
                Self(hwnd)
            }
        }
    }
    impl Drop for TestWindow {
        fn drop(&mut self) {
            let _ = unsafe { DestroyWindow(self.0) };
        }
    }

    /// 需要已解锁的 Windows 桌面。只采集本测试的白色窗口，另一个黑色窗口完全挡住它，不注入输入。
    #[test]
    #[ignore]
    fn window_capture_survives_occlusion_and_resize() {
        dpi_aware(check_capture);
    }

    fn check_capture() {
        assert!(supported() && desktop::user_desktop());
        let white = TestWindow::new(6); // SS_WHITERECT
        let black = TestWindow::new(4); // SS_BLACKRECT
        let target = Target::new(Window::identify(white.0), 1);
        assert!(
            target.point(0.5, 0.5).is_none(),
            "do not click the window on top"
        );
        let sub = super::super::Source::Window(target.clone()).subscribe(30, 0, false, false);
        let mut seq = 0;
        let mut check = |width, height| {
            let limit = Instant::now() + Duration::from_secs(5);
            loop {
                unsafe {
                    let mut msg = MSG::default();
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        DispatchMessageW(&msg);
                    }
                }
                assert!(
                    Instant::now() < limit,
                    "no {width}x{height} frame, state: {:?}, seq: {seq}, bounds: {:?}",
                    target.state(),
                    target.window.bounds()
                );
                sub.slot()
                    .wait_change(seq, 0, Duration::from_millis(25), false);
                if let Some((s, f)) = sub.slot().try_newer(seq, false) {
                    seq = s;
                    if (f.width, f.height) != (width, height) {
                        continue;
                    }
                    let pos = ((height / 2 * width + width / 2) * 4) as usize;
                    let center = &f.pixels().unwrap()[pos..pos + 3];
                    assert!(
                        center.iter().all(|v| *v > 230),
                        "expected white, got {center:?}"
                    );
                    break;
                }
            }
        };
        check(320, 240);
        drop(black);
        unsafe {
            SetWindowPos(white.0, Some(HWND_TOP), 50, 50, 400, 280, SWP_NOACTIVATE).unwrap();
            let _ = UpdateWindow(white.0);
        }
        check(400, 280);
        assert_eq!(target.point(0.25, 0.75), Some(POINT { x: 150, y: 259 }));
        drop(white);
        assert_eq!(target.state(), ApplicationState::Closed);
    }
}
