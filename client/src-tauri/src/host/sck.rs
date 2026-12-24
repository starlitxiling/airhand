//! ScreenCaptureKit 流（macOS 12.3+，声音 13+）：画面采集（`capture/sck.rs`）和声音采集（`audio/sck.rs`）共用。
//!
//! ScreenCaptureKit 是异步 API：样本在我们创建的串行队列上回调。这里把它包装成
//! "启动（等待完成）→ 回调交给闭包 → Drop 时停止（等待完成）"，调用方各自把样本放进自己的收件箱，
//! 由采集线程按需取用。

use std::ptr::NonNull;
use std::sync::{Arc, LazyLock, Mutex, Weak, mpsc};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchRetained};
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{AllocAnyThread, DefinedClass, define_class, msg_send};
use objc2_core_foundation::CFRetained;
use objc2_core_media::CMSampleBuffer;
use objc2_foundation::{NSArray, NSError, NSNumber, NSObject, NSObjectProtocol, NSString};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCShareableContent, SCStream, SCStreamConfiguration,
    SCStreamDelegate, SCStreamOutput, SCStreamOutputType, SCWindow,
};

/// ScreenCaptureKit 的异步调用最多等这么久
const TIMEOUT: Duration = Duration::from_secs(5);

/// 把不是 `Send` 的对象交给另一个线程（只在交接时用，之后只有一个线程访问）。
struct Handoff<T>(T);
unsafe impl<T> Send for Handoff<T> {}

/// 已经 retain 过的样本，可以交给采集线程处理（CMSampleBuffer 的引用计数是线程安全的）。
pub struct Sample(pub CFRetained<CMSampleBuffer>);
unsafe impl Send for Sample {}

impl Sample {
    pub fn retain(sb: &CMSampleBuffer) -> Self {
        Self(unsafe { CFRetained::retain(NonNull::from(sb)) })
    }
}

/// 错误的英文说明：只有错误域和错误码，不含操作系统按本机语言给出的文字（会发给控制端，见 `wire_detail`）。
/// 本地化的说明只写进日志。
pub fn error_code(e: &NSError) -> String {
    tracing::debug!("ScreenCaptureKit error: {}", e.localizedDescription());
    format!("{} {}", e.domain(), e.code())
}

type OnSample = Box<dyn Fn(&CMSampleBuffer, SCStreamOutputType) + Send + Sync>;
type OnStop = Box<dyn Fn(String) + Send + Sync>;

pub struct Handlers {
    on_sample: OnSample,
    on_stop: OnStop,
}

define_class!(
    // SAFETY: NSObject 没有特殊的子类化要求；本类没有实现 Drop（实例变量会被正常释放）
    #[unsafe(super(NSObject))]
    #[name = "AirhandStreamOutput"]
    #[ivars = Handlers]
    struct StreamOutput;

    unsafe impl NSObjectProtocol for StreamOutput {}

    unsafe impl SCStreamOutput for StreamOutput {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn stream_did_output(
            &self,
            _stream: &SCStream,
            sample: &CMSampleBuffer,
            kind: SCStreamOutputType,
        ) {
            (self.ivars().on_sample)(sample, kind);
        }
    }

    unsafe impl SCStreamDelegate for StreamOutput {
        #[unsafe(method(stream:didStopWithError:))]
        fn stream_did_stop(&self, _stream: &SCStream, error: &NSError) {
            (self.ivars().on_stop)(error_code(error));
        }
    }
);

impl StreamOutput {
    fn new(handlers: Handlers) -> Retained<Self> {
        let this = Self::alloc().set_ivars(handlers);
        unsafe { msg_send![super(this), init] }
    }
}

/// ScreenCaptureKit 枚举到的窗口快照（只保留跨线程安全的基础字段）。
#[derive(Debug, Clone)]
pub(crate) struct ShareableWindow {
    pub window_id: u32,
    pub title: String,
    pub owner: String,
    pub layer: isize,
    pub frame: objc2_core_foundation::CGRect,
    pub on_screen: bool,
}

/// 枚举 ScreenCaptureKit 可共享窗口（自动排除桌面元素）。调用前应确保已授予屏幕录制权限。
pub(crate) fn shareable_windows(on_screen_only: bool) -> Result<Vec<ShareableWindow>> {
    let content = shareable_content_filtered(true, on_screen_only)?;
    let windows = unsafe { content.windows() };
    let mut out = Vec::with_capacity(windows.count());
    for i in 0..windows.count() {
        let w = windows.objectAtIndex(i);
        let window_id = unsafe { w.windowID() };
        let title = unsafe { w.title() }
            .map(|s| s.to_string())
            .unwrap_or_default();
        let owner = unsafe { w.owningApplication() }
            .map(|a| unsafe { a.applicationName() }.to_string())
            .unwrap_or_default();
        let layer = unsafe { w.windowLayer() };
        let frame = unsafe { w.frame() };
        let on_screen = unsafe { w.isOnScreen() };
        out.push(ShareableWindow {
            window_id,
            title,
            owner,
            layer,
            frame,
            on_screen,
        });
    }
    Ok(out)
}

/// 查询 ScreenCaptureKit 可共享内容（显示器与窗口列表）。
fn shareable_content(on_screen_only: bool) -> Result<Retained<SCShareableContent>> {
    shareable_content_filtered(false, on_screen_only)
}

fn shareable_content_filtered(
    exclude_desktop: bool,
    on_screen_only: bool,
) -> Result<Retained<SCShareableContent>> {
    let (tx, rx) = mpsc::channel::<Result<Handoff<Retained<SCShareableContent>>, String>>();
    let block = RcBlock::new(
        move |content: *mut SCShareableContent, error: *mut NSError| {
            let r = match unsafe { Retained::retain(content) } {
                Some(c) => Ok(Handoff(c)),
                None => Err(unsafe { error.as_ref() }
                    .map(error_code)
                    .unwrap_or_else(|| "unknown error".into())),
            };
            let _ = tx.send(r);
        },
    );
    unsafe {
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
            exclude_desktop,
            on_screen_only,
            &block,
        );
    }
    Ok(rx
        .recv_timeout(TIMEOUT)
        .map_err(|_| anyhow!("ScreenCaptureKit didn't respond in time"))?
        .map_err(|e| anyhow!("can't list the screens (SCShareableContent: {e})"))?
        .0)
}

/// ScreenCaptureKit 里与某个 CoreGraphics 显示器对应的对象。
pub fn shareable_display(id: u32) -> Result<Retained<SCDisplay>> {
    let content = shareable_content(true)?;
    let displays = unsafe { content.displays() };
    (0..displays.count())
        .map(|i| displays.objectAtIndex(i))
        .find(|d| unsafe { d.displayID() } == id)
        .ok_or_else(|| anyhow!("ScreenCaptureKit doesn't know display {id}"))
}

/// 按显示器 ID 和需要排除的窗口 ID 列表构造 `SCContentFilter`；同时返回实际在 `SCShareableContent` 中匹配到的唯一窗口 ID 列表。
fn build_filter(
    content: &SCShareableContent,
    display_id: u32,
    exclude_window_ids: &[u32],
) -> Result<(Retained<SCContentFilter>, Vec<u32>)> {
    let displays = unsafe { content.displays() };
    let display = (0..displays.count())
        .map(|i| displays.objectAtIndex(i))
        .find(|d| unsafe { d.displayID() } == display_id)
        .ok_or_else(|| anyhow!("ScreenCaptureKit doesn't know display {display_id}"))?;
    let mut matched_ids = Vec::new();
    let excluded: Vec<Retained<SCWindow>> = if exclude_window_ids.is_empty() {
        Vec::new()
    } else {
        let windows = unsafe { content.windows() };
        (0..windows.count())
            .map(|i| windows.objectAtIndex(i))
            .filter(|w| {
                let id = unsafe { w.windowID() };
                if exclude_window_ids.contains(&id) {
                    if !matched_ids.contains(&id) {
                        matched_ids.push(id);
                    }
                    true
                } else {
                    false
                }
            })
            .collect()
    };
    let arr = NSArray::from_retained_slice(&excluded);
    let filter = unsafe {
        SCContentFilter::initWithDisplay_excludingWindows(SCContentFilter::alloc(), &display, &arr)
    };
    Ok((filter, matched_ids))
}

/// 计算 `required_window_ids` 中尚未出现在 `visible_window_ids` 里的去重 ID 列表。
fn missing_window_ids(visible_window_ids: &[u32], required_window_ids: &[u32]) -> Vec<u32> {
    let mut missing = Vec::new();
    for &id in required_window_ids {
        if !visible_window_ids.contains(&id) && !missing.contains(&id) {
            missing.push(id);
        }
    }
    missing
}

/// 统计切片中去重后的窗口 ID 数量。
fn unique_window_id_count(ids: &[u32]) -> usize {
    let mut unique = Vec::with_capacity(ids.len());
    for &id in ids {
        if !unique.contains(&id) {
            unique.push(id);
        }
    }
    unique.len()
}

/// 判断新建视频流登记后是否需要再刷新一次 `SCContentFilter`：
/// * 建流期间排除列表发生变化（隐私屏或屏幕标注刚开启、关闭或热插拔更换了窗口 ID）；
/// * 或建流初次匹配到的窗口中仍缺少必须由 `SCShareableContent` 显式枚举到的排除窗口
///   （如新建标注窗口尚未发布；已设置 `NSWindowSharingNone` 的隐私屏窗口由 WindowServer 合成器原生剔除，
///   被 `SCShareableContent` 省略时无需重复刷新或失败关闭）。
fn start_video_needs_filter_refresh(
    initial_excluded: &[u32],
    initial_matched_ids: &[u32],
    current_excluded: &[u32],
    current_required: &[u32],
) -> bool {
    current_excluded != initial_excluded
        || !missing_window_ids(initial_matched_ids, current_required).is_empty()
}

/// 活动视频采集流登记项：隐私屏开关或显示器变化时在线调用 `updateContentFilter`，无需重启流
struct ActiveVideo {
    display_id: u32,
    stream: Retained<SCStream>,
}

// SCStream 本身线程安全（updateContentFilter 可在任意线程调用）
unsafe impl Send for ActiveVideo {}
unsafe impl Sync for ActiveVideo {}

static VIDEO_STREAMS: LazyLock<Mutex<Vec<Weak<ActiveVideo>>>> = LazyLock::new(Default::default);

/// SCK 窗口排除列表归属方：隐私屏与屏幕透明标注互不覆盖，始终以并集应用到所有活动流。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ExclusionOwner {
    Privacy,
    Annotation,
}

impl ExclusionOwner {
    /// 该归属方的窗口是否必须在 `SCShareableContent.windows()` 中显式匹配后才允许视频流放行：
    /// * `Privacy`：黑屏窗口在 `orderFrontRegardless` 前已设为 `NSWindowSharingType::None`（`kCGWindowSharingNone`），
    ///   WindowServer 在合成器层已原生阻止所有 `ScreenCaptureKit` 流与截屏渲染该窗口，且 `SCShareableContent`
    ///   可能直接省略 `NSWindowSharingNone` 窗口；保留在 `exclude_window_ids` 并集中仅作同进程防御性过滤。
    /// * `Annotation`：透明标注覆盖窗未设置 `NSWindowSharingNone`，依赖 `SCContentFilter` 显式排除（fail-closed）。
    const fn requires_shareable_visibility(self) -> bool {
        match self {
            Self::Privacy => false,
            Self::Annotation => true,
        }
    }
}

static EXCLUSIONS: LazyLock<Mutex<std::collections::HashMap<ExclusionOwner, Vec<u32>>>> =
    LazyLock::new(Default::default);
static FILTER_UPDATE_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

fn exclusion_lists(
    map: &std::collections::HashMap<ExclusionOwner, Vec<u32>>,
) -> (Vec<u32>, Vec<u32>) {
    let mut all = Vec::new();
    let mut required = Vec::new();
    for (&owner, ids) in map {
        let must_see = owner.requires_shareable_visibility();
        for &id in ids {
            if id == 0 {
                continue;
            }
            if !all.contains(&id) {
                all.push(id);
            }
            if must_see && !required.contains(&id) {
                required.push(id);
            }
        }
    }
    all.sort_unstable();
    required.sort_unstable();
    (all, required)
}

/// 返回当前所有归属方合并去重后的 SCK 排除窗口 ID 列表。
pub(crate) fn all_excluded_window_ids() -> Vec<u32> {
    let guard = EXCLUSIONS.lock().unwrap();
    exclusion_lists(&guard).0
}

fn current_exclusion_lists() -> (Vec<u32>, Vec<u32>) {
    let guard = EXCLUSIONS.lock().unwrap();
    exclusion_lists(&guard)
}

/// 更新指定归属方的排除窗口列表，并串行将全部归属方的并集应用到所有活动 SCK 视频流。
pub(crate) fn set_excluded_windows(
    owner: ExclusionOwner,
    ids: Vec<u32>,
    required_window_ids: &[u32],
) -> Result<()> {
    let _serial = FILTER_UPDATE_LOCK.lock().unwrap();
    let union = {
        let mut guard = EXCLUSIONS.lock().unwrap();
        if ids.is_empty() {
            guard.remove(&owner);
        } else {
            guard.insert(owner, ids);
        }
        exclusion_lists(&guard).0
    };
    exclude_windows_on_all_video_streams(&union, required_window_ids)
}

/// 为全部活动视频采集流更新 `SCContentFilter`，排除 `exclude_window_ids` 中的窗口。
///
/// 当 `required_window_ids` 非空时，先校验 `SCShareableContent` 已枚举到全部指定窗口再更新各路流，
/// 避免黑屏窗口尚未被 WindowServer 发布时漏排除导致控制端闪黑。
/// 热拔出显示器时，若某路即将退出的流对应的 `display_id` 已不在 `SCShareableContent` 中，会跳过该路
/// 并继续更新其余活动显示器的流，避免单路失联阻塞整组多屏排除。
pub fn exclude_windows_on_all_video_streams(
    exclude_window_ids: &[u32],
    required_window_ids: &[u32],
) -> Result<()> {
    let content = shareable_content(false)?;
    if !required_window_ids.is_empty() {
        let windows = unsafe { content.windows() };
        let visible_ids: Vec<u32> = (0..windows.count())
            .map(|i| unsafe { windows.objectAtIndex(i).windowID() })
            .collect();
        let missing = missing_window_ids(&visible_ids, required_window_ids);
        if !missing.is_empty() {
            bail!(
                "curtain window(s) {missing:?} not yet visible in SCShareableContent ({}/{})",
                unique_window_id_count(required_window_ids).saturating_sub(missing.len()),
                unique_window_id_count(required_window_ids)
            );
        }
    }
    let active: Vec<Arc<ActiveVideo>> = {
        let mut guard = VIDEO_STREAMS.lock().unwrap();
        guard.retain(|w| w.strong_count() > 0);
        guard.iter().filter_map(Weak::upgrade).collect()
    };
    let live_displays: Vec<u32> = {
        let displays = unsafe { content.displays() };
        (0..displays.count())
            .map(|i| unsafe { displays.objectAtIndex(i).displayID() })
            .collect()
    };
    let mut first_err: Option<anyhow::Error> = None;
    for av in active {
        if !live_displays.contains(&av.display_id) {
            tracing::debug!(
                display_id = av.display_id,
                "skipping SCStream filter update for vanished display"
            );
            continue;
        }
        let (filter, _) = match build_filter(&content, av.display_id, exclude_window_ids) {
            Ok(f) => f,
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
                continue;
            }
        };
        if let Err(e) = wait(|done| unsafe {
            av.stream
                .updateContentFilter_completionHandler(&filter, Some(done))
        }) {
            let err = anyhow!(
                "SCStream updateContentFilter failed on display {} ({e})",
                av.display_id
            );
            if first_err.is_none() {
                first_err = Some(err);
            }
        }
    }
    if let Some(err) = first_err {
        return Err(err);
    }
    Ok(())
}

/// 一个正在运行的采集流，Drop 时停止。
pub struct Stream {
    stream: Retained<SCStream>,
    // 流只弱引用代理对象，需要自己持有
    _output: Retained<StreamOutput>,
    _queue: DispatchRetained<DispatchQueue>,
    // 仅视频流持有：Drop 时自动从 VIDEO_STREAMS 中失效
    _video: Option<Arc<ActiveVideo>>,
}

impl Stream {
    /// 采集整个显示器（不排除任何窗口），`kinds` 里的每种样本都交给 `on_sample`（在内部的串行队列上调用）；
    /// 流被系统停止（例如显示器拔掉、权限被收回）时调用 `on_stop`。
    pub fn start(
        display: &SCDisplay,
        config: &SCStreamConfiguration,
        kinds: &[SCStreamOutputType],
        label: &str,
        on_sample: impl Fn(&CMSampleBuffer, SCStreamOutputType) + Send + Sync + 'static,
        on_stop: impl Fn(String) + Send + Sync + 'static,
    ) -> Result<Self> {
        let filter = unsafe {
            SCContentFilter::initWithDisplay_excludingWindows(
                SCContentFilter::alloc(),
                display,
                &NSArray::new(),
            )
        };
        Self::start_with_filter(&filter, config, kinds, label, None, on_sample, on_stop)
    }

    /// 采集指定显示器画面，并自动排除当前活动隐私屏的黑屏窗口（同时登记到活动视频流列表，支持在线热更新过滤器）。
    pub fn start_video(
        display_id: u32,
        config: &SCStreamConfiguration,
        label: &str,
        on_sample: impl Fn(&CMSampleBuffer, SCStreamOutputType) + Send + Sync + 'static,
        on_stop: impl Fn(String) + Send + Sync + 'static,
    ) -> Result<Self> {
        // 串行化新流建立与 set_excluded_windows，并在过滤器复核确认前阻塞样本入队，杜绝新流首帧泄漏标注或隐私屏。
        let _serial = FILTER_UPDATE_LOCK.lock().unwrap();
        let ready = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ready_cb = ready.clone();
        let gated_sample = move |sb: &CMSampleBuffer, kind: SCStreamOutputType| {
            if !ready_cb.load(std::sync::atomic::Ordering::Acquire) {
                return;
            }
            on_sample(sb, kind);
        };

        let initial_excluded = all_excluded_window_ids();
        let content = shareable_content(false)?;
        let (filter, initial_matched_ids) = build_filter(&content, display_id, &initial_excluded)?;
        let stream = Self::start_with_filter(
            &filter,
            config,
            &[SCStreamOutputType::Screen],
            label,
            Some(display_id),
            gated_sample,
            on_stop,
        )?;
        let (current_excluded, current_required) = current_exclusion_lists();
        if start_video_needs_filter_refresh(
            &initial_excluded,
            &initial_matched_ids,
            &current_excluded,
            &current_required,
        ) {
            let content2 = shareable_content(false)?;
            let (updated, matched_ids2) = build_filter(&content2, display_id, &current_excluded)?;
            let missing_required = missing_window_ids(&matched_ids2, &current_required);
            if !missing_required.is_empty() {
                tracing::warn!(
                    display_id,
                    ?missing_required,
                    matched = matched_ids2.len(),
                    expected_required = current_required.len(),
                    "SCContentFilter verification incomplete for excluded windows; stopping stream fail-closed"
                );
                drop(stream);
                anyhow::bail!("SCContentFilter could not verify all excluded windows");
            }
            wait(|done| unsafe {
                stream
                    .stream
                    .updateContentFilter_completionHandler(&updated, Some(done))
            })
            .map_err(|e| {
                anyhow::anyhow!("refreshing SCContentFilter after stream start failed: {e}")
            })?;
        }
        ready.store(true, std::sync::atomic::Ordering::Release);
        Ok(stream)
    }

    fn start_with_filter(
        filter: &SCContentFilter,
        config: &SCStreamConfiguration,
        kinds: &[SCStreamOutputType],
        label: &str,
        video_display_id: Option<u32>,
        on_sample: impl Fn(&CMSampleBuffer, SCStreamOutputType) + Send + Sync + 'static,
        on_stop: impl Fn(String) + Send + Sync + 'static,
    ) -> Result<Self> {
        let output = StreamOutput::new(Handlers {
            on_sample: Box::new(on_sample),
            on_stop: Box::new(on_stop),
        });
        let queue = DispatchQueue::new(label, None);
        let stream = unsafe {
            SCStream::initWithFilter_configuration_delegate(
                SCStream::alloc(),
                filter,
                config,
                Some(ProtocolObject::from_ref(&*output)),
            )
        };
        for &kind in kinds {
            unsafe {
                stream.addStreamOutput_type_sampleHandlerQueue_error(
                    ProtocolObject::from_ref(&*output),
                    kind,
                    Some(&queue),
                )
            }
            .map_err(|e| anyhow!("SCStream addStreamOutput failed: {}", error_code(&e)))?;
        }
        wait(|done| unsafe { stream.startCaptureWithCompletionHandler(Some(done)) })
            .map_err(|e| anyhow!("can't start ScreenCaptureKit capture ({e})"))?;
        let video = video_display_id.map(|display_id| {
            let av = Arc::new(ActiveVideo {
                display_id,
                stream: stream.clone(),
            });
            let mut guard = VIDEO_STREAMS.lock().unwrap();
            guard.retain(|w| w.strong_count() > 0);
            guard.push(Arc::downgrade(&av));
            av
        });
        Ok(Self {
            stream,
            _output: output,
            _queue: queue,
            _video: video,
        })
    }

    fn build_window_filter(
        root: (u32, u32),
        group: &[(u32, u32)],
        crop: Option<(u32, objc2_core_foundation::CGRect)>,
        config: Option<&SCStreamConfiguration>,
    ) -> Result<Retained<SCContentFilter>> {
        let content = shareable_content(false)?;
        let windows = unsafe { content.windows() };
        let find = |(id, pid): (u32, u32)| {
            (0..windows.count())
                .map(|i| windows.objectAtIndex(i))
                .find(|w| unsafe {
                    w.windowID() == id
                        && w.owningApplication().is_none_or(|owner| {
                            let actual: i32 = msg_send![&*owner, processID];
                            actual as u32 == pid
                        })
                })
        };
        // Multi-window composition uses display-bound `includingWindows` filters cropped to the
        // group's display-clamped union bounding box, never exposing the desktop or foreign apps.
        let filter = if let Some((id, rect)) = crop {
            let mut included = Vec::with_capacity(group.len().max(1));
            let mut seen_ids = Vec::with_capacity(group.len().max(1));
            for &key in group {
                if !seen_ids.contains(&key.0)
                    && let Some(w) = find(key)
                {
                    seen_ids.push(key.0);
                    included.push(w);
                }
            }
            if included.is_empty()
                && let Some(w) = find(root)
            {
                included.push(w);
            }
            if included.is_empty() {
                bail!("selected window group is unavailable");
            }
            let displays = unsafe { content.displays() };
            let display = (0..displays.count())
                .map(|i| displays.objectAtIndex(i))
                .find(|d| unsafe { d.displayID() } == id)
                .ok_or_else(|| anyhow!("window display {id} disappeared"))?;
            unsafe {
                if let Some(config) = config {
                    config.setSourceRect(rect);
                    config.setIgnoreShadowsDisplay(included.len() <= 1);
                    config.setIncludeChildWindows(true);
                }
                SCContentFilter::initWithDisplay_includingWindows(
                    SCContentFilter::alloc(),
                    &display,
                    &NSArray::from_retained_slice(&included),
                )
            }
        } else {
            let window = find(root).ok_or_else(|| anyhow!("selected window is unavailable"))?;
            unsafe {
                SCContentFilter::initWithDesktopIndependentWindow(SCContentFilter::alloc(), &window)
            }
        };
        Ok(filter)
    }

    /// 采集应用合成窗口组（遮挡安全，不纳入全屏隐私屏排除过滤器更新列表）。
    /// 使用 `on_screen_only = false` 查找，兼容被完全遮挡或最小化的目标窗口。
    pub fn start_window_video(
        root: (u32, u32),
        group: &[(u32, u32)],
        crop: Option<(u32, objc2_core_foundation::CGRect)>,
        config: &SCStreamConfiguration,
        label: &str,
        on_sample: impl Fn(&CMSampleBuffer, SCStreamOutputType) + Send + Sync + 'static,
        on_stop: impl Fn(String) + Send + Sync + 'static,
    ) -> Result<Self> {
        let filter = Self::build_window_filter(root, group, crop, Some(config))?;
        Self::start_with_filter(
            &filter,
            config,
            &[SCStreamOutputType::Screen],
            label,
            None,
            on_sample,
            on_stop,
        )
    }

    /// 原地更新应用合成窗口采集流的 `SCContentFilter`（子窗口/弹窗/表情面板/IME 增删时避免撕裂重建 `SCStream`）。
    pub fn update_window_filter(
        &self,
        root: (u32, u32),
        group: &[(u32, u32)],
        crop: Option<(u32, objc2_core_foundation::CGRect)>,
    ) -> Result<()> {
        let filter = Self::build_window_filter(root, group, crop, None)?;
        wait(|done| unsafe {
            self.stream
                .updateContentFilter_completionHandler(&filter, Some(done))
        })
        .map_err(|e| anyhow!("SCStream updateContentFilter failed ({e})"))
    }

    /// 修改配置（例如帧率），不中断采集。
    pub fn update(&self, config: &SCStreamConfiguration) {
        unsafe {
            self.stream
                .updateConfiguration_completionHandler(config, None)
        };
    }

    /// 同步修改配置并等待完成（例如单窗口实时缩放），失败时返回错误供调用方重建流。
    pub fn update_sync(&self, config: &SCStreamConfiguration) -> Result<()> {
        wait(|done| unsafe {
            self.stream
                .updateConfiguration_completionHandler(config, Some(done))
        })
        .map_err(|e| anyhow!("SCStream updateConfiguration failed ({e})"))
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        let stream = &self.stream;
        if let Err(e) = wait(|done| unsafe { stream.stopCaptureWithCompletionHandler(Some(done)) })
        {
            tracing::debug!("stopping ScreenCaptureKit capture: {e}");
        }
    }
}

/// 调用一个带完成回调的异步方法并等待结果。
fn wait(call: impl FnOnce(&block2::DynBlock<dyn Fn(*mut NSError)>)) -> Result<(), String> {
    let (tx, rx) = mpsc::channel::<Option<String>>();
    let block = RcBlock::new(move |e: *mut NSError| {
        let _ = tx.send(unsafe { e.as_ref() }.map(error_code));
    });
    call(&block);
    match rx.recv_timeout(TIMEOUT) {
        Ok(None) => Ok(()),
        Ok(Some(e)) => Err(e),
        Err(_) => Err("timed out".into()),
    }
}

/// 画面样本的状态（`SCFrameStatus`）：只有 `Complete` 的样本带有新画面，`Idle` 表示画面没有变化。
pub fn frame_status(sb: &CMSampleBuffer) -> Option<isize> {
    use objc2_foundation::NSDictionary;
    let array = unsafe { sb.sample_attachments_array(false) }?;
    // CFArray / CFDictionary 与 NSArray / NSDictionary 是"免费桥接"的同一种对象
    let array: &NSArray<NSDictionary<NSString, NSNumber>> =
        unsafe { &*CFRetained::as_ptr(&array).as_ptr().cast() };
    if array.count() == 0 {
        return None;
    }
    let info = array.objectAtIndex(0);
    let key: &NSString = unsafe { objc2_screen_capture_kit::SCStreamFrameInfoStatus };
    info.objectForKey(key).map(|n| n.integerValue())
}

// SCStream 本身是线程安全的（启动、停止、更新配置都可以在任意线程调用）
unsafe impl Send for Stream {}

#[cfg(test)]
pub(crate) fn require_permission() -> bool {
    let ok = crate::host::macos::screen_allowed();
    if !ok {
        println!("没有屏幕录制权限，跳过（系统设置 → 隐私与安全性 → 屏幕与系统录音）");
    }
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_window_ids_deduplicates_and_tracks_visibility() {
        assert!(missing_window_ids(&[10, 20, 30], &[10, 30]).is_empty());
        assert_eq!(
            missing_window_ids(&[10, 20], &[10, 30, 30, 40]),
            vec![30, 40]
        );
        assert!(missing_window_ids(&[], &[]).is_empty());
    }

    #[test]
    fn exclusion_lists_separates_compositor_excluded_privacy_from_required_annotation() {
        let mut map = std::collections::HashMap::new();
        map.insert(ExclusionOwner::Privacy, vec![202, 0, 101, 202]);
        let (all, required) = exclusion_lists(&map);
        assert_eq!(all, vec![101, 202]);
        assert!(
            required.is_empty(),
            "NSWindowSharingNone privacy curtains must not require SCShareableContent visibility"
        );

        map.insert(ExclusionOwner::Annotation, vec![305, 101]);
        let (all, required) = exclusion_lists(&map);
        assert_eq!(all, vec![101, 202, 305]);
        assert_eq!(required, vec![101, 305]);
    }

    #[test]
    fn start_video_refresh_detects_concurrent_changes_and_handles_omitted_privacy_curtains() {
        // Steady state: no exclusions
        assert!(!start_video_needs_filter_refresh(&[], &[], &[], &[]));

        // Privacy curtains with NSWindowSharingNone omitted from SCShareableContent:
        // initial_matched_ids is empty, current_required is empty -> no redundant refresh or fail-closed bail!
        assert!(!start_video_needs_filter_refresh(
            &[101, 102],
            &[],
            &[101, 102],
            &[],
        ));

        // Mixed Privacy (101, omitted by SCK) + Annotation (301, required and matched) -> steady
        assert!(!start_video_needs_filter_refresh(
            &[101, 301],
            &[301],
            &[101, 301],
            &[301],
        ));

        // Mixed Privacy (101) + Annotation (301, required and NOT yet matched) -> must refresh!
        assert!(start_video_needs_filter_refresh(
            &[101, 301],
            &[],
            &[101, 301],
            &[301],
        ));

        // Privacy enabled, disabled, or hotplug swapped IDs while stream was starting -> must refresh
        assert!(start_video_needs_filter_refresh(&[], &[], &[101, 102], &[]));
        assert!(start_video_needs_filter_refresh(
            &[101, 102],
            &[],
            &[101, 102, 201, 202],
            &[],
        ));
        assert!(start_video_needs_filter_refresh(&[101], &[101], &[], &[]));
    }
}
