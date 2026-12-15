//! Windows 的虚拟麦克风：Steam Streaming Microphone（Steam 远程同乐的虚拟声卡驱动，Valve 的、微软签过名的）。
//!
//! 它有一对设备：播放设备"扬声器 (Steam Streaming Microphone)"和录音设备"麦克风 (Steam Streaming Microphone)"，
//! 写进播放设备的字节**原样**从录音设备出来。驱动不换格式，所以两边的格式必须一样，否则录到的声音会变调
//! （实测播放端 48 kHz 立体声、录音端 44.1 kHz 单声道时，1 kHz 的声音录出来是 459 Hz = 1000 × 44100 / 96000）：
//!
//! * 两个设备的设备格式（声音设置里的"默认格式"）一样：共享模式，系统把声音换成那个格式；
//! * 不一样（这台电脑上就是）：独占模式，直接按录音端的格式写进播放端。不改系统的声音设置，
//!   独占的只是这个虚拟设备，而且只在控制端打开麦克风期间（Steam 远程同乐这时用不了它）。
//!
//! 设备按接口名（"Steam Streaming Microphone"）找，不按显示名：显示名前面的"扬声器""麦克风"随系统语言变。
//! 两个端点都可用才算就绪，缺少端点时由 [`super::steam`] 检查驱动来源。

use anyhow::{Context, Result, anyhow, bail};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_NOT_FOUND, HANDLE, HLOCAL, LocalFree, PROPERTYKEY, RPC_E_CHANGED_MODE,
    S_FALSE, S_OK,
};
use windows::Win32::Media::Audio::*;
use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows::Win32::Security::{TOKEN_QUERY, TOKEN_USER};
use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize, STGM_READ,
};
use windows::Win32::System::RemoteDesktop::{
    ProcessIdToSessionId, WTSGetActiveConsoleSessionId, WTSQueryUserToken,
};
use windows::Win32::System::Threading::{GetCurrentProcess, GetCurrentProcessId, OpenProcessToken};
use windows::Win32::System::Variant::{VT_BLOB, VT_LPWSTR};
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows::core::{GUID, HRESULT, HSTRING, Interface, PWSTR};

use airhand_proto::media::AUDIO_SAMPLE_RATE;
use airhand_proto::session::MicState;

use super::default_input::{self, AudioRole, FileRestoreStore, InputDeviceBackend, RestoreOutcome};
use super::{Format, Output, Sample, Status, steam};

/// 设备的接口名（`PKEY_DeviceInterface_FriendlyName`，不随系统语言变）
const STEAM_MIC: &str = "Steam Streaming Microphone";
const PKEY_DEVICE_INTERFACE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x026e516e_b814_414b_83cd_856d6fef4822),
    pid: 2,
};
/// 共享模式的缓冲：100 ms
const SHARED_BUFFER_HNS: i64 = 1_000_000;
/// 独占模式的缓冲：40 ms（写得越多延迟越大，播放线程每 5 ms 补一次）
const EXCLUSIVE_BUFFER_HNS: i64 = 400_000;

/// 找到的一对设备
struct Pair {
    render: IMMDevice,
    capture_id: String,
    /// 两边的设备格式（`WAVEFORMATEX` 的字节）
    render_format: Vec<u8>,
    capture_format: Vec<u8>,
}

const LOCAL_SYSTEM_SID: &str = "S-1-5-18";

/// RAII guard for per-thread COM initialization. Pairs `CoUninitialize` only when
/// `CoInitializeEx` returned `S_OK` or `S_FALSE`; allows already-initialized STA threads
/// (`RPC_E_CHANGED_MODE`) without uninitializing them.
struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    fn init_mta() -> std::result::Result<Self, String> {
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

fn to_erole(role: AudioRole) -> ERole {
    match role {
        AudioRole::Console => eConsole,
        AudioRole::Multimedia => eMultimedia,
        AudioRole::Communications => eCommunications,
    }
}

unsafe fn endpoint_id(device: &IMMDevice) -> windows::core::Result<String> {
    let raw: PWSTR = unsafe { device.GetId()? };
    let s = unsafe { raw.to_string() }.unwrap_or_default();
    unsafe { CoTaskMemFree(Some(raw.0.cast())) };
    Ok(s)
}

unsafe fn token_user_sid(token: HANDLE) -> std::result::Result<String, String> {
    let buf = crate::winsvc::ipc::token_user_buf(token)
        .ok_or_else(|| "GetTokenInformation(TokenUser) failed".to_string())?;
    let user = unsafe { &*(buf.as_ptr().cast::<TOKEN_USER>()) };
    let mut sid_pwstr = PWSTR::null();
    unsafe { ConvertSidToStringSidW(user.User.Sid, &mut sid_pwstr) }
        .map_err(|e| format!("ConvertSidToStringSidW: {e}"))?;
    let sid = unsafe { sid_pwstr.to_string() }.unwrap_or_default();
    let _ = unsafe { LocalFree(Some(HLOCAL(sid_pwstr.0.cast()))) };
    if sid.is_empty() {
        Err("ConvertSidToStringSidW returned empty SID".into())
    } else {
        Ok(sid)
    }
}

fn active_user_sid() -> std::result::Result<String, String> {
    unsafe {
        let mut proc_token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut proc_token)
            .map_err(|e| format!("OpenProcessToken: {e}"))?;
        let proc_sid = token_user_sid(proc_token);
        let _ = CloseHandle(proc_token);
        let proc_sid = proc_sid?;
        if proc_sid != LOCAL_SYSTEM_SID {
            return Ok(proc_sid);
        }
        // In Windows Service --agent mode (LocalSystem), bind to the active console session user
        // and verify our agent process actually belongs to that console session.
        let console_session = WTSGetActiveConsoleSessionId();
        if console_session == u32::MAX {
            return Err("no active console session".into());
        }
        let mut my_session = 0u32;
        if ProcessIdToSessionId(GetCurrentProcessId(), &mut my_session).is_ok()
            && my_session != console_session
        {
            return Err(format!(
                "agent session {my_session} does not match active console session {console_session}"
            ));
        }
        let mut user_token = HANDLE::default();
        WTSQueryUserToken(console_session, &mut user_token)
            .map_err(|e| format!("WTSQueryUserToken(session {console_session}): {e}"))?;
        let user_sid = token_user_sid(user_token);
        let _ = CloseHandle(user_token);
        user_sid
    }
}

pub(super) struct WinInputBackend;

impl InputDeviceBackend for WinInputBackend {
    fn roles(&self) -> &'static [AudioRole] {
        AudioRole::WINDOWS
    }

    fn owner_id(&self) -> std::result::Result<String, String> {
        active_user_sid()
    }

    fn get_default(&self, role: AudioRole) -> std::result::Result<Option<String>, String> {
        let _com = ComGuard::init_mta()?;
        unsafe {
            let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(|e| format!("MMDeviceEnumerator: 0x{:08x}", e.code().0 as u32))?;
            match en.GetDefaultAudioEndpoint(eCapture, to_erole(role)) {
                Ok(dev) => {
                    let id = endpoint_id(&dev)
                        .map_err(|e| format!("GetId: 0x{:08x}", e.code().0 as u32))?;
                    Ok((!id.is_empty()).then_some(id))
                }
                Err(e) if e.code() == HRESULT::from_win32(ERROR_NOT_FOUND.0) => Ok(None),
                Err(e) => Err(format!(
                    "GetDefaultAudioEndpoint({role:?}): 0x{:08x}",
                    e.code().0 as u32
                )),
            }
        }
    }

    fn set_default(&mut self, role: AudioRole, device_id: &str) -> std::result::Result<(), String> {
        let _com = ComGuard::init_mta()?;
        unsafe {
            let policy = crate::host::audio::mute::windows::PolicyConfig::create()
                .map_err(|e| format!("IPolicyConfig: 0x{:08x}", e.code().0 as u32))?;
            policy
                .set_default_endpoint(device_id, to_erole(role))
                .map_err(|e| format!("SetDefaultEndpoint({role:?}): 0x{:08x}", e.code().0 as u32))
        }
    }

    fn device_exists(&self, device_id: &str) -> std::result::Result<bool, String> {
        if device_id.is_empty() {
            return Ok(false);
        }
        let _com = ComGuard::init_mta()?;
        unsafe {
            let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(|e| format!("MMDeviceEnumerator: 0x{:08x}", e.code().0 as u32))?;
            let wide = HSTRING::from(device_id);
            let dev = match en.GetDevice(&wide) {
                Ok(d) => d,
                Err(e) if e.code() == HRESULT::from_win32(ERROR_NOT_FOUND.0) => return Ok(false),
                Err(e) => return Err(format!("GetDevice: 0x{:08x}", e.code().0 as u32)),
            };
            let state = dev
                .GetState()
                .map_err(|e| format!("GetState: 0x{:08x}", e.code().0 as u32))?;
            if state != DEVICE_STATE_ACTIVE {
                return Ok(false);
            }
            let ep: IMMEndpoint = dev
                .cast()
                .map_err(|e| format!("QueryInterface(IMMEndpoint): 0x{:08x}", e.code().0 as u32))?;
            let flow = ep
                .GetDataFlow()
                .map_err(|e| format!("GetDataFlow: 0x{:08x}", e.code().0 as u32))?;
            Ok(flow == eCapture)
        }
    }
}

pub(crate) fn has_pending_restore() -> bool {
    if cfg!(test) {
        return false;
    }
    FileRestoreStore::production().has_any_pending()
}

/// Attempts stale recovery for the currently logged-in console user.
/// Returns `Ok(true)` if pending restore files still remain on disk (e.g. boot before user login
/// or temporarily unplugged USB mic), `Ok(false)` once cleanly resolved or nothing is pending.
pub(crate) fn try_recover_pending() -> Result<bool> {
    if cfg!(test) {
        return Ok(false);
    }
    let mut store = FileRestoreStore::production();
    if !store.has_any_pending() {
        return Ok(false);
    }
    let mut backend = WinInputBackend;
    let outcome = default_input::recover_stale(&mut backend, &mut store).map_err(|e| anyhow!(e))?;
    Ok(matches!(
        outcome,
        RestoreOutcome::PartialPending | RestoreOutcome::OwnerMismatch
    ) || store.has_any_pending())
}

pub(crate) fn cleanup_stale() -> Result<()> {
    try_recover_pending().map(|_| ())
}

/// 有没有 Steam Streaming Microphone（不打开）
pub fn probe() -> Status {
    match find() {
        Ok(Some(_)) => (MicState::Ready, None),
        Ok(None) => steam::probe_missing(),
        Err(e) => {
            tracing::warn!("can't look for the virtual microphone: {e:#}");
            (
                MicState::Failed,
                Some(crate::host::capture::wire_detail(&e)),
            )
        }
    }
}

/// 打开播放端（见模块说明：两边格式一样用共享模式，不一样用独占模式按录音端的格式写）
pub fn open() -> Result<Option<Box<dyn Output>>> {
    let Some(pair) = find()? else {
        return Ok(None);
    };
    let capture = Format::parse(&pair.capture_format).context("the microphone's format")?;
    let render = Format::parse(&pair.render_format).context("the speaker side's format")?;
    let same = render.sample == capture.sample
        && render.channels == capture.channels
        && render.rate == capture.rate;
    unsafe {
        let out = if same {
            shared(&pair.render, pair.capture_id)?
        } else {
            exclusive(&pair.render, &pair.capture_format, capture, pair.capture_id)?
        };
        out.client.Start()?;
        tracing::info!(
            shared = same,
            ?render,
            ?capture,
            "writing into Steam Streaming Microphone"
        );
        Ok(Some(Box::new(out)))
    }
}

fn find() -> Result<Option<Pair>> {
    unsafe {
        // 每个线程都要初始化 COM（重复调用没关系）
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .context("can't create MMDeviceEnumerator")?;
        let (Some((render, render_format)), Some((capture_dev, capture_format))) =
            (find_flow(&en, eRender)?, find_flow(&en, eCapture)?)
        else {
            return Ok(None);
        };
        let capture_id = endpoint_id(&capture_dev).context("Steam Streaming Microphone capture ID")?;
        Ok(Some(Pair {
            render,
            capture_id,
            render_format,
            capture_format,
        }))
    }
}

/// 一个方向上的 Steam Streaming Microphone 和它的设备格式
unsafe fn find_flow(
    en: &IMMDeviceEnumerator,
    flow: EDataFlow,
) -> Result<Option<(IMMDevice, Vec<u8>)>> {
    unsafe {
        let all = en.EnumAudioEndpoints(
            flow,
            DEVICE_STATE(DEVICE_STATE_ACTIVE.0 | DEVICE_STATE_DISABLED.0),
        )?;
        let mut disabled = false;
        for i in 0..all.GetCount()? {
            let Ok(device) = all.Item(i) else { continue };
            let Ok(store) = device.OpenPropertyStore(STGM_READ) else {
                continue;
            };
            if string_prop(&store, &PKEY_DEVICE_INTERFACE_FRIENDLY_NAME).as_deref()
                != Some(STEAM_MIC)
            {
                continue;
            }
            if device.GetState()? == DEVICE_STATE_DISABLED {
                disabled = true;
                continue;
            }
            let format = blob_prop(&store, &PKEY_AudioEngine_DeviceFormat)
                .context("Steam Streaming Microphone has no device format")?;
            return Ok(Some((device, format)));
        }
        if disabled {
            bail!("Enable both Steam Streaming Microphone devices in Windows sound settings");
        }
        Ok(None)
    }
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

unsafe fn blob_prop(store: &IPropertyStore, key: &PROPERTYKEY) -> Option<Vec<u8>> {
    unsafe {
        let mut v = store.GetValue(key).ok()?;
        let b = (v.Anonymous.Anonymous.vt == VT_BLOB).then(|| {
            let blob = &v.Anonymous.Anonymous.Anonymous.blob;
            if blob.pBlobData.is_null() {
                Vec::new()
            } else {
                std::slice::from_raw_parts(blob.pBlobData, blob.cbSize as usize).to_vec()
            }
        });
        let _ = PropVariantClear(&mut v);
        b.filter(|b| !b.is_empty())
    }
}

/// 写进播放端
struct Wasapi {
    client: IAudioClient,
    render: IAudioRenderClient,
    capture_id: String,
    /// 缓冲多少帧
    size: u32,
    fmt: Format,
}

/// 共享模式：交给系统的是 48 kHz 单声道 float，系统换成设备格式
unsafe fn shared(device: &IMMDevice, capture_id: String) -> Result<Wasapi> {
    unsafe {
        let fmt = Format {
            sample: Sample::F32,
            channels: 1,
            rate: AUDIO_SAMPLE_RATE,
            block_align: 4,
        };
        let wave = WAVEFORMATEX {
            wFormatTag: 3, // WAVE_FORMAT_IEEE_FLOAT
            nChannels: 1,
            nSamplesPerSec: AUDIO_SAMPLE_RATE,
            nAvgBytesPerSec: AUDIO_SAMPLE_RATE * 4,
            nBlockAlign: 4,
            wBitsPerSample: 32,
            cbSize: 0,
        };
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                SHARED_BUFFER_HNS,
                0,
                &wave,
                None,
            )
            .context("can't open Steam Streaming Microphone (shared)")?;
        finish(client, fmt, capture_id)
    }
}

/// 独占模式：按录音端的设备格式（`wave`，解析出来是 `fmt`）直接写进播放端
unsafe fn exclusive(
    device: &IMMDevice,
    wave: &[u8],
    fmt: Format,
    capture_id: String,
) -> Result<Wasapi> {
    unsafe {
        let ptr = wave.as_ptr().cast::<WAVEFORMATEX>();
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        let client = match client.Initialize(
            AUDCLNT_SHAREMODE_EXCLUSIVE,
            0,
            EXCLUSIVE_BUFFER_HNS,
            0,
            ptr,
            None,
        ) {
            Ok(()) => client,
            // 缓冲的大小要对齐到设备的要求：按它给的大小重新来一次（初始化失败的 IAudioClient 不能再用）
            Err(e) if e.code() == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED => {
                let frames = client.GetBufferSize()?;
                let hns = (10_000_000.0 * frames as f64 / fmt.rate as f64).round() as i64;
                let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
                client.Initialize(AUDCLNT_SHAREMODE_EXCLUSIVE, 0, hns, 0, ptr, None)?;
                client
            }
            Err(e) if e.code() == AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED => bail!(
                "exclusive mode is turned off for Steam Streaming Microphone: allow it in the sound settings, \
                 or give its speaker and microphone sides the same default format ({e})"
            ),
            Err(e) if e.code() == AUDCLNT_E_DEVICE_IN_USE => {
                bail!(
                    "Steam Streaming Microphone is in use by another program (Steam Remote Play?): {e}"
                )
            }
            Err(e) => return Err(e).context("can't open Steam Streaming Microphone (exclusive)"),
        };
        finish(client, fmt, capture_id)
    }
}

unsafe fn finish(client: IAudioClient, fmt: Format, capture_id: String) -> Result<Wasapi> {
    unsafe {
        let size = client.GetBufferSize()?;
        tracing::debug!(frames = size, rate = fmt.rate, "virtual microphone buffer");
        let render: IAudioRenderClient = client.GetService()?;
        Ok(Wasapi {
            client,
            render,
            capture_id,
            size,
            fmt,
        })
    }
}

impl Output for Wasapi {
    fn format(&self) -> Format {
        self.fmt
    }

    fn virtual_input_id(&self) -> Option<String> {
        (!self.capture_id.is_empty()).then(|| self.capture_id.clone())
    }

    fn buffered(&mut self) -> Result<(usize, usize)> {
        let padding = unsafe { self.client.GetCurrentPadding()? };
        Ok((padding as usize, self.size as usize))
    }

    fn write(&mut self, frames: usize, fill: &mut dyn FnMut(&mut [u8])) -> Result<()> {
        unsafe {
            let p = self.render.GetBuffer(frames as u32)?;
            let buf = std::slice::from_raw_parts_mut(p, frames * self.fmt.block_align);
            fill(buf);
            self.render.ReleaseBuffer(frames as u32, 0)?;
        }
        Ok(())
    }
}

impl Drop for Wasapi {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::host::mic::{MicInput, open as open_mic, tests::goertzel};
    use airhand_link::host::MicSink;
    use airhand_proto::media::{self, AudioHeader};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    /// 从"麦克风 (Steam Streaming Microphone)"录音（共享模式，系统换成 48 kHz 单声道 float），像本机的程序那样
    pub(crate) struct Recorder {
        client: IAudioClient,
        capture: IAudioCaptureClient,
    }

    impl Recorder {
        pub(crate) fn open() -> Result<Self> {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                let en: IMMDeviceEnumerator =
                    CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
                let (device, _) =
                    find_flow(&en, eCapture)?.context("no Steam Streaming Microphone")?;
                let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
                let wave = WAVEFORMATEX {
                    wFormatTag: 3,
                    nChannels: 1,
                    nSamplesPerSec: AUDIO_SAMPLE_RATE,
                    nAvgBytesPerSec: AUDIO_SAMPLE_RATE * 4,
                    nBlockAlign: 4,
                    wBitsPerSample: 32,
                    cbSize: 0,
                };
                client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                    2_000_000,
                    0,
                    &wave,
                    None,
                )?;
                let capture: IAudioCaptureClient = client.GetService()?;
                client.Start()?;
                Ok(Self { client, capture })
            }
        }

        pub(crate) fn read(&mut self, out: &mut Vec<f32>) -> Result<()> {
            unsafe {
                while self.capture.GetNextPacketSize()? > 0 {
                    let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0u32, 0u32);
                    self.capture
                        .GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                    if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                        out.resize(out.len() + frames as usize, 0.0);
                    } else {
                        let s = std::slice::from_raw_parts(data.cast::<f32>(), frames as usize);
                        out.extend_from_slice(s);
                    }
                    self.capture.ReleaseBuffer(frames)?;
                }
                Ok(())
            }
        }
    }

    impl Drop for Recorder {
        fn drop(&mut self) {
            unsafe {
                let _ = self.client.Stop();
            }
        }
    }

    /// 需要这台电脑上有可用的 Steam Streaming Microphone。
    /// 像控制端那样每 20 ms 发一包 1 kHz 的声音，从"麦克风 (Steam Streaming Microphone)"录到的应该还是 1 kHz：
    /// 设备的格式对不上的话会变调（见模块说明）。
    /// `cargo test --lib mic_reaches_steam_streaming_microphone -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn mic_reaches_steam_streaming_microphone() {
        let _ = tracing_subscriber::fmt()
            .with_env_filter("debug")
            .try_init();
        assert_eq!(
            probe().0,
            MicState::Ready,
            "no Steam Streaming Microphone on this computer"
        );
        let input = Arc::new(MicInput::default());
        let lease = open_mic(7, &input, (MicState::Ready, None)).expect("the microphone is free");
        let mut rec = Recorder::open().expect("record from Steam Streaming Microphone");
        let mut enc = opus::Encoder::new(
            AUDIO_SAMPLE_RATE,
            opus::Channels::Mono,
            opus::Application::Voip,
        )
        .unwrap();
        let mut phase = 0f64;
        let mut opus_buf = vec![0u8; 1000];
        let mut recorded = Vec::new();
        let start = Instant::now();
        for seq in 1..=100u32 {
            let at = start + Duration::from_millis(20 * (seq as u64 - 1));
            std::thread::sleep(at.saturating_duration_since(Instant::now()));
            let pcm: Vec<f32> = (0..960)
                .map(|_| {
                    let v = phase.sin() as f32 * 0.5;
                    phase += 2.0 * std::f64::consts::PI * 1000.0 / AUDIO_SAMPLE_RATE as f64;
                    v
                })
                .collect();
            let len = enc.encode_float(&pcm, &mut opus_buf).unwrap();
            let h = AudioHeader {
                seq,
                start: seq == 1,
                capture_us: seq as u64 * 20_000,
            };
            input.packet(media::frame(&h.encode(), &[&opus_buf[..len]])[4..].to_vec());
            rec.read(&mut recorded).unwrap();
        }
        std::thread::sleep(Duration::from_millis(200));
        rec.read(&mut recorded).unwrap();
        println!("status: {:?}", lease.status());
        assert_eq!(lease.status().0, MicState::Ready, "{:?}", lease.status());
        let voice: Vec<f32> = recorded
            .iter()
            .copied()
            .skip_while(|v| v.abs() < 0.05)
            .collect();
        let secs = voice.len() as f64 / AUDIO_SAMPLE_RATE as f64;
        let at = |f| goertzel(&voice, AUDIO_SAMPLE_RATE as f64, f);
        let (tone, others) = (at(1000.0), [at(459.0), at(500.0), at(918.0), at(1088.0)]);
        println!(
            "recorded {secs:.2} s of voice: 1 kHz {tone:.3}, 459/500/918/1088 Hz {others:.4?}"
        );
        assert!(secs > 1.0, "too little voice came out of the microphone");
        assert!(
            others.iter().all(|o| tone > o * 20.0),
            "the voice came out at the wrong pitch"
        );
        drop(rec);
        drop(lease);
    }
}
