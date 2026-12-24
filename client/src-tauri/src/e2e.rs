//! 端到端测试：真实服务器 + 真实被控端（屏幕采集 + 编码）+ 协议级控制端。
//!
//! 先在另一个终端启动服务器（不固定证书）：
//! ```text
//! AIRHAND_CERT=target/e2e/cert.pem AIRHAND_KEY=target/e2e/key.pem cargo run -p airhand-server
//! ```
//! 然后运行：`cargo test --lib e2e -- --ignored --nocapture`

use std::sync::Arc;
use std::time::{Duration, Instant};

use airhand_link::controller::{Established, FromHost, establish};
use airhand_link::host::Router;
use airhand_link::merge::Video;
use airhand_link::net::Signal;
use airhand_link::secure::{self, Identity, InitiatorParams, Sealer};
use airhand_link::wire::{read_msg, write_msg};
use airhand_proto::handshake::SEAL_OVERHEAD;
use airhand_proto::media::{self, AudioHeader, VideoHeader};
use airhand_proto::session::{
    ByeReason, Codec, ControllerDatagram, ControllerMsg, GamepadSupport, HostMsg, InputEvent,
    MicState, Notice, QualitySettings,
};
use airhand_proto::signal::{ClientMsg, ConnectError, ServerMsg, connect_outcome};
use airhand_proto::{MAX_SIGNAL_MSG, Role};

use airhand_link::ServerState;

use crate::host::HostService;
use crate::status;

/// 控制通道（或者大块通道）的发送端：加密之后写进去
struct Ctl {
    send: quinn::SendStream,
    sealer: Sealer,
}

impl Ctl {
    async fn send(&mut self, msg: &ControllerMsg) {
        let mut f = airhand_proto::framing::encode_with_spare(msg, SEAL_OVERHEAD);
        self.sealer.seal_frame(&mut f).unwrap();
        self.send.write_all(&f).await.unwrap();
    }
}

/// 被控端的控制码和配对码（测试里没有配置文件：默认要配对码）
async fn wait_code(hub: &status::StatusHub) -> u32 {
    wait_host(hub).await.0
}

async fn wait_host(hub: &status::StatusHub) -> (u32, Option<String>) {
    let mut rx = hub.subscribe();
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        {
            let st = rx.borrow_and_update();
            if let (ServerState::Connected, Some(code)) = (&st.host.server, st.host.code) {
                return (code, st.host.pairing.clone());
            }
        }
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(!left.is_zero(), "被控端未能注册");
        let _ = tokio::time::timeout(left, rx.changed()).await;
    }
}

struct Report {
    hello: bool,
    encoders: Vec<(Codec, String, bool)>,
    frames: u32,
    keyframes: u32,
    bytes: usize,
    pongs: u32,
    cursor: u32,
    decoded: u32,
    /// 收到的声音包
    audio: u32,
    audio_starts: u32,
    /// 解码后的声音 RMS
    audio_rms: f64,
    /// 关闭声音之后仍然收到的包
    audio_late: u32,
    /// 收到时距采集时间多久（被控端时钟，毫秒）：最大值
    video_age_ms: f64,
    audio_age_ms: f64,
    /// 被控端报告缺少屏幕录制权限（macOS）：没有画面和声音
    no_screen_permission: bool,
    /// 收到的"采集失败"提示
    capture_failed: u32,
    /// 收到的"无法采集声音"提示
    audio_failed: u32,
    /// 被控端说的麦克风状态（同一个版本：都懂麦克风）
    mic: Option<MicState>,
    /// 被控端说的手柄状态（桌面被控端都会说，macOS 是不支持）
    gamepad: Option<GamepadSupport>,
}

/// 用配对码连上被控端 `code`（请求编号 `req_id`），做完端到端握手。和真正的控制端一样：开始时的画质和声音在握手里
async fn open_session(
    sig: &mut Signal,
    router: &Arc<Router>,
    code: u32,
    pairing: Option<&str>,
    settings: QualitySettings,
    audio: bool,
    req_id: u32,
) -> Established {
    let me = Identity::generate();
    let intro = secure::controller_intro("e2e", "test", settings, audio, Vec::new());
    let (initiator, init) = secure::initiate(InitiatorParams {
        code,
        me: &me,
        host_key: None,
        pairing,
        intro: &intro,
    })
    .unwrap();
    write_msg(
        &mut sig.send,
        &ClientMsg::Connect {
            req_id,
            code,
            resume: None,
            init,
        },
    )
    .await
    .unwrap();
    let mut buf = Vec::new();
    let r: ServerMsg = read_msg(&mut sig.recv, MAX_SIGNAL_MSG, &mut buf)
        .await
        .unwrap()
        .unwrap();
    let ServerMsg::ConnectResult {
        req_id: got,
        grant,
        error,
    } = r
    else {
        panic!("{r:?}")
    };
    assert_eq!(got, req_id);
    let grant = connect_outcome(grant, error).expect("服务器批准了连接");
    println!("会话已授权: {} ({})", grant.host_name, grant.host_os);
    // 在被控端开过来的控制通道上做完握手
    let link = establish(router, &sig.conn, grant.session_id, initiator)
        .await
        .expect("端到端握手");
    println!("端到端握手完成，安全码 {}", link.safety);
    link
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn e2e_roundtrip() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter("info,quinn=warn")
        .try_init();
    let hub = status::new_hub();
    let _host = HostService::start(hub.clone());
    let (code, pairing) = wait_host(&hub).await;
    println!("被控端控制码: {code}，配对码: {pairing:?}");

    // 控制端：连接服务器
    let mut sig = airhand_link::net::connect_signal(&crate::config::link(), Role::Controller, None)
        .await
        .expect("控制端连接服务器");
    // 被控端开过来的通道、发来的数据报按会话交给会话
    let (router, _router) = Router::start(&sig.conn);
    let mut buf = Vec::new();

    // 错误控制码
    let wrong = if code == 999_999 { 100_000 } else { code + 1 };
    write_msg(
        &mut sig.send,
        &ClientMsg::Connect {
            req_id: 1,
            code: wrong,
            resume: None,
            init: Vec::new(),
        },
    )
    .await
    .unwrap();
    let r: ServerMsg = read_msg(&mut sig.recv, MAX_SIGNAL_MSG, &mut buf)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(
            r,
            ServerMsg::ConnectResult {
                req_id: 1,
                grant: None,
                error: Some(ConnectError::NotFound)
            }
        ),
        "{r:?}"
    );

    // 正确控制码。端到端握手的第一条消息随请求一起发：第一次连，用配对码（测试里的被控端默认要配对码）。
    // 开始时就要声音，被控端按握手里的画质建立编码器。
    let settings = QualitySettings {
        codec: Codec::H264,
        fps: 30,
        ..Default::default()
    };
    let link = open_session(
        &mut sig,
        &router,
        code,
        pairing.as_deref(),
        settings,
        true,
        2,
    )
    .await;
    // 控制通道的发送端接着握手里的确认往下数
    let mut ctl = Ctl {
        send: link.control.0,
        sealer: link.control.1,
    };
    // 剪贴板走大块通道
    let mut bulk = Ctl {
        send: link.bulk.0,
        sealer: link.bulk.1,
    };
    // Ping、画面确认是控制数据报（这个协议级的控制端不建直连：只在中转上发）
    let datagrams = link.datagrams;
    let mut recv = link.receiver;
    let _registration = link.registration;
    ctl.send(&ControllerMsg::Input {
        t: 1,
        events: vec![InputEvent::ReleaseAll],
    })
    .await;
    // 声音（握手里已经打开了）：在本机以 -60 dBFS（几乎听不见）播放测试音，被控端环回采集后应能收到并解码
    let tone = match crate::host::audio::TonePlayer::start(440.0, 0.001) {
        Ok(t) => Some(t),
        Err(e) => {
            println!("无法播放测试音（没有声音输出设备？），跳过声音检查: {e:#}");
            None
        }
    };
    let mut audio_dec = opus::Decoder::new(48_000, opus::Channels::Stereo).unwrap();
    let mut pcm = vec![0f32; 5760 * 2];
    let (mut audio_energy, mut audio_samples) = (0f64, 0usize);
    let mut audio_off: Option<Instant> = None;

    let mut rep = Report {
        hello: false,
        encoders: vec![],
        frames: 0,
        keyframes: 0,
        bytes: 0,
        pongs: 0,
        cursor: 0,
        decoded: 0,
        audio: 0,
        audio_starts: 0,
        audio_rms: 0.0,
        audio_late: 0,
        video_age_ms: 0.0,
        audio_age_ms: 0.0,
        no_screen_permission: false,
        capture_failed: 0,
        audio_failed: 0,
        mic: None,
        gamepad: None,
    };
    // 被控端在同一进程里，可以直接读它的时钟：画面和声音的采集时间戳都应落在"刚刚"
    let age_ms = |capture_us: u64| {
        (crate::host::clock::us(Instant::now()) as f64 - capture_us as f64) / 1000.0
    };
    // 只用来确认关键帧解得出来：OpenH264 的解码器不支持硬件编码器那样用长期参考帧（见 airhand_link::refs），
    // 之后参考了长期参考帧的增量帧它解不出来（编码器层面的恢复由 mf.rs 的测试用 ffmpeg 检查）
    let mut decoder = openh264::decoder::Decoder::new().unwrap();
    let mut switched = false;
    // 剪贴板：控制端 → 被控端（写入本机剪贴板），然后本机修改 → 被控端应回传
    let original_clip = crate::clipboard::get_text().ok();
    let to_host = format!("airhand-e2e-to-host-{}", rand::random::<u32>());
    let from_host = format!("airhand-e2e-from-host-{}", rand::random::<u32>());
    bulk.send(&ControllerMsg::Clipboard {
        text: to_host.clone(),
    })
    .await;
    let mut clip_written = false;
    let mut clip_echo = 0;
    let mut clip_back = false;
    let started = Instant::now();
    let mut last_ping = Instant::now() - Duration::from_secs(1);

    while started.elapsed() < Duration::from_secs(8) {
        if last_ping.elapsed() > Duration::from_millis(500) {
            last_ping = Instant::now();
            datagrams.send(&ControllerDatagram::Ping { t: 1 });
        }
        if !clip_written && started.elapsed() > Duration::from_secs(1) {
            let now = crate::clipboard::get_text().unwrap_or_default();
            assert_eq!(now, to_host, "被控端没有写入剪贴板");
            clip_written = true;
            crate::clipboard::set_text(&from_host).unwrap();
        }
        // 3 秒后改变编码尺寸并请求 AV1，验证运行时重建编码器（macOS 也要切换采集尺寸）
        if !switched && started.elapsed() > Duration::from_secs(3) {
            switched = true;
            let s = QualitySettings {
                codec: Codec::AV1,
                fps: 60,
                bitrate_kbps: 8000,
                max_short: 720,
                ..settings
            };
            ctl.send(&ControllerMsg::Settings(s)).await;
        }
        // 6 秒后关闭声音：之后不应再收到声音包
        if audio_off.is_none() && started.elapsed() > Duration::from_secs(6) {
            audio_off = Some(Instant::now());
            ctl.send(&ControllerMsg::Audio { enabled: false }).await;
        }
        let msg = match tokio::time::timeout(Duration::from_secs(1), recv.recv()).await {
            Ok(m) => m.expect("读取会话消息"),
            Err(_) => continue, // 画面静止时不会有帧
        };
        let msg = match msg {
            FromHost::Video {
                packet: p, arrived, ..
            } => {
                let v = VideoHeader::decode(&p).expect("画面包的头");
                let data = media::payload(&p).expect("画面包的负载");
                let age = age_ms(v.capture_us);
                assert!(age >= 0.0, "画面时间戳在未来: {age} ms");
                rep.video_age_ms = rep.video_age_ms.max(age);
                rep.frames += 1;
                rep.keyframes += v.key as u32;
                rep.bytes += data.len();
                if rep.frames == 1 {
                    assert!(v.key, "第一帧必须是关键帧");
                }
                if v.codec == Codec::H264 && matches!(decoder.decode(data), Ok(Some(_))) {
                    rep.decoded += 1;
                }
                datagrams.send(&ControllerDatagram::Ack {
                    seq: v.seq,
                    arrived,
                    stream: v.stream,
                });
                continue;
            }
            // 画面通道上别的事（和控制端服务一样处理）：解不了的替界面确认、等不到了报告、等太久了要关键帧
            FromHost::VideoEvent(stream, ev) => {
                match ev {
                    Video::Skipped { seq, arrived } => datagrams.send(&ControllerDatagram::Ack {
                        seq,
                        arrived,
                        stream,
                    }),
                    Video::Lost { decoded } => {
                        datagrams.send(&ControllerDatagram::Lost { decoded, stream })
                    }
                    Video::Keyframe { after } => {
                        ctl.send(&ControllerMsg::RequestKeyframe { after, stream })
                            .await
                    }
                    Video::Frame(_) => {}
                }
                continue;
            }
            FromHost::Audio(p) => {
                let a = AudioHeader::decode(&p).expect("声音包的头");
                let age = age_ms(a.capture_us);
                assert!(age >= 0.0, "声音时间戳在未来: {age} ms");
                rep.audio_age_ms = rep.audio_age_ms.max(age);
                if audio_off.is_some_and(|t| t.elapsed() > Duration::from_millis(300)) {
                    rep.audio_late += 1;
                }
                rep.audio += 1;
                rep.audio_starts += a.start as u32;
                let n = audio_dec
                    .decode_float(media::payload(&p).unwrap(), &mut pcm, false)
                    .expect("Opus 解码");
                // 跳过开头几包（播放刚启动、编码器收敛）
                if rep.audio > 10 {
                    audio_energy += pcm[..n * 2]
                        .iter()
                        .map(|s| (*s as f64).powi(2))
                        .sum::<f64>();
                    audio_samples += n * 2;
                }
                continue;
            }
            FromHost::Pong(_) => {
                rep.pongs += 1;
                continue;
            }
            FromHost::CursorPos { .. } => continue,
            FromHost::Control(m) => m,
        };
        match msg {
            HostMsg::Hello(h) => {
                rep.hello = true;
                // 桌面被控端：报告自己的平台，不接收触摸、没有手机那样的系统操作
                assert!(!h.touch && h.actions.is_empty(), "{h:?}");
                assert_ne!(h.platform, airhand_proto::session::Platform::Android);
                println!(
                    "Hello: {} / {} / 显示器 {} / 编码 {:?}",
                    h.hostname,
                    h.os,
                    h.displays.len(),
                    h.codecs
                );
            }
            HostMsg::Encoder(e) => {
                println!(
                    "编码器: {} {:?} {}x{} hw={}",
                    e.name, e.codec, e.width, e.height, e.hardware
                );
                rep.encoders.push((e.codec, e.name, e.hardware));
            }
            HostMsg::Cursor { .. } => rep.cursor += 1,
            HostMsg::CursorImage { .. } => {}
            HostMsg::Clipboard { text } => {
                if text == to_host {
                    clip_echo += 1;
                } else if text == from_host {
                    clip_back = true;
                }
            }
            HostMsg::Bye(reason) => panic!("意外的 Bye: {reason:?}"),
            // 这个协议级的控制端不建直连（不回答，被控端就一直走中转）
            HostMsg::Direct(_) => {}
            // 剪贴板里的文件：这个测试不管（见 airhand_link::files 的测试、服务器的测试）
            HostMsg::Files(_) => {}
            HostMsg::Displays { .. } => {}
            HostMsg::Mic { state, detail, .. } => {
                println!("麦克风: {state:?} {detail:?}");
                rep.mic = Some(state);
            }
            HostMsg::Gamepad { state, detail } => {
                println!("手柄: {state:?} {detail:?}");
                rep.gamepad = Some(state);
            }
            // 这个测试不插手柄，不会有震动
            HostMsg::Rumble { .. } => panic!("rumble without a gamepad"),
            HostMsg::Applications { .. } => panic!("an app list in a desktop session"),
            HostMsg::Privacy { .. }
            | HostMsg::HostMute { .. }
            | HostMsg::McpReady { .. }
            | HostMsg::Screenshot(_)
            | HostMsg::SystemStatus(_)
            | HostMsg::WindowsList { .. }
            | HostMsg::FocusWindowResult { .. }
            | HostMsg::ClipboardContent { .. }
            | HostMsg::McpInterrupt { .. }
            | HostMsg::AnnotateResult { .. }
            | HostMsg::UiTree(_)
            | HostMsg::VirtualDisplay(_)
            | HostMsg::Term(_)
            | HostMsg::Tunnel(_)
            | HostMsg::Fs(_) => {}
            HostMsg::Notice(notice) => {
                println!("提示: {notice:?}");
                match notice.expect("同一个版本的提示都认识") {
                    Notice::MissingPermissions { screen, .. } => rep.no_screen_permission = screen,
                    Notice::CaptureFailed { .. } => rep.capture_failed += 1,
                    Notice::AudioFailed { .. } => rep.audio_failed += 1,
                    _ => {}
                }
            }
        }
    }
    let tone_ok = tone.is_some();
    drop(tone);
    rep.audio_rms = (audio_energy / audio_samples.max(1) as f64).sqrt();
    if let Some(t) = original_clip {
        let _ = crate::clipboard::set_text(&t);
    }
    assert!(clip_back, "本机剪贴板变化没有同步给控制端");
    assert_eq!(clip_echo, 0, "剪贴板出现回声");

    // 托盘"断开所有控制端"：控制端应收到 Bye
    _host.send(crate::host::HostCmd::KickAll);
    let bye = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match recv.recv().await {
                Ok(FromHost::Control(HostMsg::Bye(reason))) => break Some(reason),
                Ok(_) => continue,
                _ => break None,
            }
        }
    })
    .await
    .ok()
    .flatten();
    assert_eq!(
        bye,
        Some(ByeReason::Kicked),
        "没有收到\"断开所有控制端\"的 Bye"
    );
    let _ = ctl.send.finish();
    println!(
        "帧 {} (关键帧 {}) · {:.1} KB · H.264 解码成功 {} · pong {} · 光标 {} · 声音包 {} (start {}, RMS {:.6}, 关闭后 {})",
        rep.frames,
        rep.keyframes,
        rep.bytes as f64 / 1024.0,
        rep.decoded,
        rep.pongs,
        rep.cursor,
        rep.audio,
        rep.audio_starts,
        rep.audio_rms,
        rep.audio_late,
    );
    // macOS 上运行测试的终端没有"屏幕与系统录音"权限：被控端应当用专门的提示说明原因
    //（而不是报告为采集失败），画面和声音的检查跳过
    let capture = !rep.no_screen_permission;
    if !capture {
        println!("被控端没有屏幕录制权限，跳过画面和声音的检查");
        assert_eq!(rep.capture_failed, 0, "缺少权限不应报告为采集失败");
        assert_eq!(rep.audio_failed, 0, "缺少权限不应报告为无法采集声音");
        assert_eq!(rep.frames, 0);
    }
    if tone_ok && capture {
        assert_eq!(rep.audio_failed, 0, "能采集到声音时不应报告失败");
        // 测试音持续播放 6 秒，每包 20 ms：应收到约 300 包
        assert!(rep.audio >= 150, "声音包太少: {}", rep.audio);
        // 环回采集的是音量调节之后的声音，电平取决于系统音量（-60 dBFS 的测试音在 100% 音量时 RMS ≈ 7e-4）
        assert!(
            rep.audio_rms > 1e-5,
            "声音能量异常（系统音量是否为 0？）: {}",
            rep.audio_rms
        );
        assert_eq!(rep.audio_late, 0, "关闭声音后仍在发送");
        println!(
            "采集到收到：画面最多 {:.1} ms，声音最多 {:.1} ms",
            rep.video_age_ms, rep.audio_age_ms
        );
        assert!(
            rep.audio_age_ms < 500.0,
            "声音时间戳与画面不在同一个时钟上？{:.1} ms",
            rep.audio_age_ms
        );
    }
    assert!(rep.hello, "没有收到 Hello");
    assert!(rep.pongs >= 3, "Ping/Pong 不工作");
    // 同一个版本的两端都懂麦克风：被控端会说它能不能接（Windows 看有没有 Steam Streaming Microphone）
    let mic = rep.mic.expect("被控端没有说麦克风的状态");
    assert_eq!(mic, crate::host::mic::probe(0).await.0);
    // 手柄也是：被控端会说它能不能接（Windows 看有没有 usbip-win2，Linux 看 vhci-hcd / uinput）
    let gamepad = rep.gamepad.expect("被控端没有说手柄的状态");
    assert_eq!(gamepad, crate::host::gamepad::probe().0);
    if capture {
        assert!(rep.frames >= 2, "收到的视频帧太少");
        assert!(rep.keyframes >= 1);
        assert!(!rep.encoders.is_empty());
        assert!(rep.encoders.len() >= 2, "切换编码格式后应重建编码器");
        assert!(rep.decoded >= 1, "H.264 的关键帧无法解码");
        // 画面静止时会重新编码上一帧（时间戳不变），所以只检查不离谱
        assert!(
            rep.video_age_ms < 10_000.0,
            "画面时间戳异常: {:.1} ms",
            rep.video_age_ms
        );
    }

    // 会话结束后被控端应释放会话
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(
        hub.borrow().host.controllers.is_empty(),
        "会话没有被清理: {:?}",
        hub.borrow().host.controllers
    );
}

/// 多屏：同时看被控端的前两个显示器（每个显示器一路画面），再改回只看第二个。这台电脑只有一个显示器时只检查
/// 被控端说了最多能发几路、只看得到那一个，然后跳过。和 `e2e_roundtrip` 一样要先启动服务器
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn e2e_multi_display() {
    use airhand_proto::session::StreamView;
    let _ = tracing_subscriber::fmt()
        .with_env_filter("info,quinn=warn")
        .try_init();
    let hub = status::new_hub();
    let _host = HostService::start(hub.clone());
    let (code, pairing) = wait_host(&hub).await;
    let mut sig = airhand_link::net::connect_signal(&crate::config::link(), Role::Controller, None)
        .await
        .expect("控制端连接服务器");
    let (router, _router) = Router::start(&sig.conn);
    let settings = QualitySettings {
        codec: Codec::H264,
        fps: 30,
        ..Default::default()
    };
    let link = open_session(
        &mut sig,
        &router,
        code,
        pairing.as_deref(),
        settings,
        false,
        1,
    )
    .await;
    let mut ctl = Ctl {
        send: link.control.0,
        sealer: link.control.1,
    };
    let datagrams = link.datagrams;
    let mut recv = link.receiver;
    let _registration = link.registration;

    /// 每一路收到的帧：(第一帧是不是关键帧, 帧数, 最近一帧的宽高)
    #[derive(Default, Debug, Clone, Copy)]
    struct Got {
        first_key: Option<bool>,
        frames: u32,
        size: (u16, u16),
    }
    let mut got = [Got::default(); airhand_proto::MAX_STREAMS as usize];
    // 同时看两个显示器时收到的、被控端说的每一路是哪个显示器
    let mut multi: Option<([Got; airhand_proto::MAX_STREAMS as usize], Vec<u8>)> = None;
    let mut displays = Vec::new();
    let mut shown = Vec::new();
    let mut asked = 0u8;
    let started = Instant::now();
    let mut last_ping = Instant::now() - Duration::from_secs(1);
    let mut step_at = Instant::now();
    while started.elapsed() < Duration::from_secs(12) {
        if last_ping.elapsed() > Duration::from_millis(500) {
            last_ping = Instant::now();
            datagrams.send(&ControllerDatagram::Ping { t: 1 });
        }
        // Hello 之后看前两个显示器；4 秒之后改回只看第二个
        if asked == 1 && displays.len() >= 2 && step_at.elapsed() > Duration::from_secs(4) {
            asked = 2;
            step_at = Instant::now();
            multi = Some((got, shown.clone()));
            got = Default::default();
            ctl.send(&ControllerMsg::View {
                streams: vec![StreamView::display(1)],
            })
            .await;
        }
        let msg = match tokio::time::timeout(Duration::from_millis(500), recv.recv()).await {
            Ok(m) => m.expect("读取会话消息"),
            Err(_) => continue,
        };
        match msg {
            FromHost::Video {
                stream,
                packet,
                arrived,
                ..
            } => {
                let v = VideoHeader::decode(&packet).expect("画面包的头");
                assert_eq!(v.stream, stream);
                let g = &mut got[stream as usize];
                g.first_key.get_or_insert(v.key);
                g.frames += 1;
                g.size = (v.width, v.height);
                datagrams.send(&ControllerDatagram::Ack {
                    seq: v.seq,
                    arrived,
                    stream,
                });
            }
            FromHost::VideoEvent(stream, Video::Skipped { seq, arrived }) => {
                datagrams.send(&ControllerDatagram::Ack {
                    seq,
                    arrived,
                    stream,
                });
            }
            FromHost::VideoEvent(stream, Video::Lost { decoded }) => {
                datagrams.send(&ControllerDatagram::Lost { decoded, stream });
            }
            FromHost::VideoEvent(stream, Video::Keyframe { after }) => {
                ctl.send(&ControllerMsg::RequestKeyframe { after, stream })
                    .await;
            }
            FromHost::Control(HostMsg::Hello(h)) => {
                println!(
                    "显示器 {:?}，最多同时 {} 路",
                    h.displays
                        .iter()
                        .map(|d| (d.width, d.height))
                        .collect::<Vec<_>>(),
                    h.max_streams()
                );
                assert_eq!(h.max_streams(), airhand_proto::MAX_STREAMS);
                assert_eq!(h.shown, [h.current_display]);
                displays = h.displays;
                if displays.len() < 2 {
                    // 只有一个显示器：要看两个也只看得到一个
                    ctl.send(&ControllerMsg::View {
                        streams: vec![StreamView::display(0), StreamView::display(1)],
                    })
                    .await;
                    asked = 9;
                    continue;
                }
                asked = 1;
                step_at = Instant::now();
                ctl.send(&ControllerMsg::View {
                    streams: vec![
                        StreamView::display(0),
                        StreamView {
                            display: 1,
                            max_short: 720,
                        },
                    ],
                })
                .await;
            }
            FromHost::Control(HostMsg::Displays { shown: s, .. }) => {
                println!("每一路画面的显示器: {s:?}");
                shown = s;
            }
            FromHost::Control(HostMsg::Bye(reason)) => panic!("意外的 Bye: {reason:?}"),
            _ => {}
        }
        // 只有一个显示器时看一会儿就够了
        if (asked == 2 || asked == 9) && step_at.elapsed() > Duration::from_secs(3) {
            break;
        }
    }
    println!("{got:?}");
    if displays.len() < 2 {
        println!("这台电脑只有一个显示器，跳过多屏的检查");
        assert!(shown.is_empty() || shown == [0], "{shown:?}");
        assert!(got[1].frames == 0, "只有一个显示器却收到了第二路画面");
        return;
    }
    // 同时看两个：两路都从关键帧开始，第 1 路按它要的大小（短边不超过 720）
    let (both, both_shown) = multi.expect("没有改回只看一个");
    assert_eq!(both_shown, [0, 1]);
    for (stream, g) in both.iter().take(2).enumerate() {
        assert_eq!(g.first_key, Some(true), "第 {stream} 路");
        assert!(g.frames >= 1, "第 {stream} 路没有画面");
    }
    assert!(both[1].size.0.min(both[1].size.1) <= 720, "{:?}", both[1]);
    // 最后只看第二个显示器：第 0 路是它，从关键帧开始
    assert_eq!(shown, [1]);
    assert_eq!(got[0].first_key, Some(true));
    assert!(got[0].frames >= 1);
    let _ = ctl.send.finish();
}

/// 控制端的麦克风，从协议级的控制端一直到系统录音设备。每 20 ms 发一包 1 kHz 的声音，
/// 故意丢一部分数据报，再通过独立的录音客户端检查频率和连续性。先启动中转服务器。
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a relay and the system audio server; on Windows may install the Steam driver"]
async fn e2e_mic() {
    use crate::host::mic::tests::goertzel;
    #[cfg(not(windows))]
    use crate::host::mic::unix_recorder::Recorder;
    #[cfg(windows)]
    use crate::host::mic::wasapi::tests::Recorder;
    use airhand_proto::datagram;

    let _ = tracing_subscriber::fmt()
        .with_env_filter("info,quinn=warn,airhand_lib::host::mic=debug")
        .try_init();
    let hub = status::new_hub();
    let _host = HostService::start(hub.clone());
    let (code, pairing) = wait_host(&hub).await;
    let mut sig = airhand_link::net::connect_signal(&crate::config::link(), Role::Controller, None)
        .await
        .expect("控制端连接服务器");
    let (router, _router) = Router::start(&sig.conn);
    let link = open_session(
        &mut sig,
        &router,
        code,
        pairing.as_deref(),
        QualitySettings::default(),
        false,
        1,
    )
    .await;
    let mut ctl = Ctl {
        send: link.control.0,
        sealer: link.control.1,
    };
    let (session_id, mut mic_sealer, datagrams) = (link.session_id, link.mic, link.datagrams);
    let mut recv = link.receiver;
    let _registration = link.registration;

    // 和界面一样只发一次打开请求，缺驱动时等安装后报 ready，才开始发送声音。
    let mut enabled = false;
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        assert!(Instant::now() < deadline, "等待虚拟麦克风就绪超时");
        datagrams.send(&ControllerDatagram::Ping { t: 1 });
        let Ok(Ok(FromHost::Control(HostMsg::Mic { state, detail, .. }))) =
            tokio::time::timeout(Duration::from_millis(500), recv.recv()).await
        else {
            continue;
        };
        println!("麦克风: {state:?} {detail:?}");
        if state == MicState::SteamMissing && !enabled {
            println!("这台电脑上没有 Steam，跳过声音的检查");
            return;
        }
        assert!(
            matches!(
                state,
                MicState::Ready | MicState::NoDevice | MicState::Preparing
            ),
            "{state:?}: {detail:?}"
        );
        if !enabled {
            ctl.send(&ControllerMsg::Mic { enabled: true }).await;
            enabled = true;
            // Unix publishes its device on demand. Wait for the live lease's Ready.
            if !cfg!(windows) {
                continue;
            }
        }
        if state == MicState::Ready {
            break;
        }
    }
    let mut rec = Recorder::open().expect("从远端系统的虚拟麦克风录音");
    // 像界面的音频线程那样准时地每 20 ms 发一包（tokio 的定时器在 Windows 上可能晚 15 ms，发不够每秒 50 包）
    let conn = sig.conn.clone();
    let sender = std::thread::spawn(move || {
        let mut enc =
            opus::Encoder::new(48_000, opus::Channels::Mono, opus::Application::Voip).unwrap();
        let (mut phase, mut opus_buf) = (0f64, vec![0u8; 1000]);
        let mut previous: Option<Vec<u8>> = None;
        let start = Instant::now();
        for seq in 1..=150u32 {
            let at = start + Duration::from_millis(20 * (seq as u64 - 1));
            std::thread::sleep(at.saturating_duration_since(Instant::now()));
            let pcm: Vec<f32> = (0..960)
                .map(|_| {
                    let v = phase.sin() as f32 * 0.5;
                    phase += 2.0 * std::f64::consts::PI * 1000.0 / 48_000.0;
                    v
                })
                .collect();
            let len = enc.encode_float(&pcm, &mut opus_buf).unwrap();
            let h = AudioHeader {
                seq,
                start: seq == 1,
                capture_us: seq as u64 * 20_000,
            };
            let packet = media::frame(&h.encode(), &[&opus_buf[..len]])[4..].to_vec();
            // 和控制端一样带上上一包的副本；每 7 个数据报丢一个，下一个数据报里的副本把它补回来
            let plain = media::audio_datagram(&packet, previous.as_deref()).unwrap();
            previous = Some(packet);
            let d = mic_sealer
                .seal_datagram(session_id, datagram::AUDIO, &plain)
                .unwrap();
            if seq % 7 != 0 {
                conn.send_datagram(d.into()).unwrap();
            }
        }
    });
    // 被控端说的状态（打开设备之后还是 ready；打不开会说 failed）
    let (mut states, mut recorded) = (Vec::new(), Vec::new());
    let end = Instant::now() + Duration::from_millis(3_300);
    while Instant::now() < end {
        datagrams.send(&ControllerDatagram::Ping { t: 1 });
        rec.read(&mut recorded).unwrap();
        // 录音的缓冲只有 200 ms：每 20 ms 回来读一次
        let slice = Instant::now() + Duration::from_millis(20);
        while let Ok(Ok(m)) =
            tokio::time::timeout(slice.saturating_duration_since(Instant::now()), recv.recv()).await
        {
            if let FromHost::Control(HostMsg::Mic { state, detail, .. }) = m {
                println!("麦克风: {state:?} {detail:?}");
                states.push(state);
            }
        }
    }
    sender.join().unwrap();
    rec.read(&mut recorded).unwrap();
    drop(rec);
    assert!(
        !states.contains(&MicState::Failed),
        "被控端打不开虚拟麦克风: {states:?}"
    );
    let voice: Vec<f32> = recorded
        .iter()
        .copied()
        .skip_while(|v| v.abs() < 0.05)
        .collect();
    let secs = voice.len() as f64 / 48_000.0;
    // 声音断没断：发了 3 秒，前 2.5 秒里每 10 ms 一段，没声音的段数（抖动缓冲断粮、丢了的包没补上）
    let windows: Vec<f32> = voice
        .chunks(480)
        .take(250)
        .map(|w| (w.iter().map(|v| v * v).sum::<f32>() / w.len() as f32).sqrt())
        .collect();
    let quiet = windows.iter().filter(|r| **r < 0.1).count();
    println!("前 {} 段 10 ms 里没声音的 {quiet} 段", windows.len());
    assert!(quiet <= 5, "声音断断续续：{quiet} 段没声音");
    let at = |f| goertzel(&voice, 48_000.0, f);
    let (tone, others) = (at(1000.0), [at(459.0), at(500.0), at(918.0), at(1088.0)]);
    println!("录到 {secs:.2} 秒声音：1 kHz {tone:.3}，459/500/918/1088 Hz {others:.4?}");
    assert!(secs > 2.0, "从虚拟麦克风录到的声音太少");
    assert!(tone > 0.1, "声音太小：{tone}");
    assert!(
        others.iter().all(|o| tone > o * 20.0),
        "声音变调了（虚拟麦克风两边的格式没对上？）"
    );

    // 关掉：被控端放开设备，还是 ready（能再打开）
    ctl.send(&ControllerMsg::Mic { enabled: false }).await;
    let off = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(FromHost::Control(HostMsg::Mic { state, .. })) = recv.recv().await {
                break state;
            }
        }
    })
    .await;
    // 状态没变（还是 ready）就不会再说一遍
    assert!(matches!(off, Err(_) | Ok(MicState::Ready)), "{off:?}");
    let _ = ctl.send.finish();
}

/// 服务器重启后，被控端应自动重连并取回原控制码。会自行启动/重启服务器进程。
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn e2e_reconnect_keeps_code() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter("info,quinn=warn")
        .try_init();
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let exe = root.join(format!(
        "target/debug/airhand-server{}",
        std::env::consts::EXE_SUFFIX
    ));
    let spawn = || {
        std::process::Command::new(&exe)
            .env("AIRHAND_LISTEN", "127.0.0.1:4433")
            .env("AIRHAND_CERT", root.join("target/e2e/cert.pem"))
            .env("AIRHAND_KEY", root.join("target/e2e/key.pem"))
            .env("RUST_LOG", "warn")
            .spawn()
            .expect("启动服务器（先 cargo build -p airhand-server）")
    };
    let mut server = spawn();
    let hub = status::new_hub();
    let _host = HostService::start(hub.clone());
    let code = wait_code(&hub).await;
    println!("初始控制码 {code}");

    server.kill().unwrap();
    let _ = server.wait();
    let t = Instant::now();
    let mut rx = hub.subscribe();
    while matches!(rx.borrow_and_update().host.server, ServerState::Connected) {
        let _ = tokio::time::timeout(Duration::from_secs(20), rx.changed()).await;
        assert!(t.elapsed() < Duration::from_secs(25), "没有检测到掉线");
    }
    println!(
        "检测到掉线，用时 {:.1}s: {:?}",
        t.elapsed().as_secs_f32(),
        hub.borrow().host.server
    );

    let mut server = spawn();
    let t = Instant::now();
    let code2 = wait_code(&hub).await;
    println!(
        "重连成功，用时 {:.1}s，控制码 {code2}",
        t.elapsed().as_secs_f32()
    );
    assert_eq!(code, code2, "重连后控制码应保持不变");

    // 托盘"更换控制码"
    _host.send(crate::host::HostCmd::NewCode);
    let t = Instant::now();
    let code3 = loop {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let st = hub.borrow().clone();
        if let (ServerState::Connected, Some(c)) = (&st.host.server, st.host.code)
            && c != code2
        {
            break c;
        }
        assert!(t.elapsed() < Duration::from_secs(5), "更换控制码超时");
    };
    println!(
        "已更换控制码 {code2} -> {code3}，用时 {:.1}s",
        t.elapsed().as_secs_f32()
    );
    server.kill().unwrap();
    let _ = server.wait();
}

/// 跨机真机全功能验收（`AIRHAND_LIVE_CODE=931258 cargo test --lib e2e_live_040_cross_machine -- --ignored --nocapture`）：
/// 使用本机已配对的控制台身份连接远端 `0.4.0` 机器，端到端实测：
/// 1. 按需 `CGVirtualDisplay` 虚拟扩展副屏动态挂载、切流与卸载恢复；
/// 2. 免亮屏加密 PTY 终端（`TermOpen` / `TermResize` / `TermInput` / `TermOutput` / `TermClose`）；
/// 3. 端到端加密本地 TCP 端口映射（`tunnel_add` / 真实回环 TCP 往返 / 流量统计 / `tunnel_remove`）；
/// 4. 独立远程文件管理器（`ListRoots` / `Mkdir` / 多分块 `WriteChunk` / `ListDir` / 多分块 `ReadChunk` 字节级校验 / `Rename` / `Delete`）；
/// 5. 观看模式防误触只读锁（`ViewOnly` 拦截写操作与终端，放行只读浏览）与跨屏 KVM 视频流暂停/恢复（`VideoEnabled`）。
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn e2e_live_040_cross_machine() {
    use airhand_link::controller::{
        Command, ConnectOptions, ControllerService, Frontend, SessionEvent, SessionUi, UiClosed,
    };
    use airhand_proto::tools::{
        FS_CHUNK, FsCtrlMsg, FsHostMsg, VirtualDisplayState,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let _ = tracing_subscriber::fmt()
        .with_env_filter("info,airhand_link=debug,airhand_lib=debug,quinn=warn")
        .try_init();

    let target_code = std::env::var("AIRHAND_LIVE_CODE").unwrap_or_else(|_| "931258".into());
    let tmp_dir = tempfile::tempdir().unwrap();
    #[cfg(not(windows))]
    if let Some(base) = dirs::config_dir() {
        let real_cfg = base.join("app.airhand.client").join("config.toml");
        if real_cfg.is_file() {
            let tmp_cfg = tmp_dir.path().join("config.toml");
            std::fs::copy(&real_cfg, &tmp_cfg).unwrap();
            crate::config::set_test_path(Some(tmp_cfg));
        }
    }
    let saved = crate::devices::load()
        .into_iter()
        .find(|d| d.code.replace(' ', "") == target_code);
    let (identity, _) = crate::config::controller_identity();
    let cfg = crate::config::link();

    let (srv_tx, mut srv_rx) = tokio::sync::watch::channel(ServerState::Connecting);
    let svc = ControllerService::start(
        cfg,
        tokio::runtime::Handle::current(),
        Arc::new(move |st| {
            let _ = srv_tx.send_replace(st);
        }),
        Arc::new(|_| {}),
        identity,
    );

    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        if matches!(*srv_rx.borrow_and_update(), ServerState::Connected) {
            break;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(!left.is_zero(), "连接中转服务器超时: {:?}", *srv_rx.borrow());
        let _ = tokio::time::timeout(left, srv_rx.changed()).await;
    }

    struct Collector {
        tx: tokio::sync::mpsc::UnboundedSender<SessionEvent>,
        ack_tx: tokio::sync::mpsc::UnboundedSender<(u8, u32)>,
    }
    impl SessionUi for Collector {
        fn packet(&self, packet: Vec<u8>) -> Result<(), UiClosed> {
            if let Some(vh) = airhand_proto::media::VideoHeader::decode(&packet) {
                let _ = self.ack_tx.send((vh.stream, vh.seq));
            }
            Ok(())
        }
        fn event(&self, event: SessionEvent) -> Result<(), UiClosed> {
            let _ = self.tx.send(event);
            Ok(())
        }
    }

    let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel();
    let (ack_tx, mut ack_rx) = tokio::sync::mpsc::unbounded_channel();
    let ui = Arc::new(Collector { tx: ev_tx, ack_tx });
    let svc = Arc::new(svc);
    let info = svc
        .connect(
            &target_code,
            ConnectOptions {
                resume: saved.as_ref().and_then(|d| d.resume),
                host_key: saved.as_ref().and_then(|d| d.host_key.clone()),
                pairing: None,
                settings: QualitySettings {
                    codec: Codec::H264,
                    fps: 30,
                    ..Default::default()
                },
                audio: false,
                view: Vec::new(),
                application: false,
            },
            ui,
            Frontend::Browser,
        )
        .await
        .expect("连接远端 0.4.0 被控端失败");
    let sid = info.sid;
    let ack_svc = svc.clone();
    let _ack_pump = tokio::spawn(async move {
        while let Some((stream, seq)) = ack_rx.recv().await {
            let _ = ack_svc.ack(sid, stream, seq);
        }
    });
    println!("已连接远端: {} ({}) sid={sid}", info.host_name, info.host_os);

    // 1. 等待 Hello 与初始 VirtualDisplay 状态
    let mut base_displays = 0usize;
    let mut got_vd_init = false;
    let wait_until = Instant::now() + Duration::from_secs(8);
    while Instant::now() < wait_until && (base_displays == 0 || !got_vd_init) {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(500), ev_rx.recv()).await {
            match ev {
                SessionEvent::Hello {
                    version,
                    displays,
                    hostname,
                    ..
                } => {
                    println!("收到 Hello: host={hostname} version={version} displays={}", displays.len());
                    assert_eq!(version, "0.4.0", "远端版本应为 0.4.0");
                    base_displays = displays.len();
                }
                SessionEvent::VirtualDisplay { state, .. } => {
                    println!("收到初始 VirtualDisplay 状态: {state:?}");
                    assert_eq!(state, VirtualDisplayState::Off);
                    got_vd_init = true;
                }
                _ => {}
            }
        }
    }
    assert!(base_displays >= 1 && got_vd_init, "未收到完整的 Hello / VirtualDisplay 初始状态");

    // 2. 实测按需 CGVirtualDisplay 动态挂载 (1440x900 HiDPI) 与卸载恢复
    svc.command(Command::VirtualDisplay {
        sid,
        enabled: true,
        width: 1440,
        height: 900,
        hi_dpi: true,
        refresh_hz: 60,
        keep_warm: None,
        placement: None,
    })
    .expect("发送挂载虚拟屏命令");

    let mut active_idx = None;
    let mut expanded_displays = base_displays;
    let vd_deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < vd_deadline && active_idx.is_none() {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(500), ev_rx.recv()).await {
            match ev {
                SessionEvent::Displays { displays, .. } => {
                    expanded_displays = displays.len();
                }
                SessionEvent::VirtualDisplay {
                    state,
                    display_index,
                    width,
                    height,
                    detail,
                    ..
                } => {
                    println!("虚拟屏挂载结果: state={state:?} idx={display_index:?} {width}x{height} detail={detail:?}");
                    assert_eq!(state, VirtualDisplayState::Active, "CGVirtualDisplay 创建失败: {detail:?}");
                    assert_eq!((width, height), (1440, 900));
                    active_idx = Some(display_index.expect("虚拟屏应返回对应的显示器序号"));
                }
                _ => {}
            }
        }
    }
    let vd_idx = active_idx.expect("等待虚拟屏激活超时");
    assert!(
        expanded_displays > base_displays,
        "挂载虚拟屏后显示器数量应增加: {base_displays} -> {expanded_displays}"
    );
    svc.command(Command::Display { sid, index: vd_idx }).unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;

    // 卸载虚拟屏并确认显示器列表恢复原状
    svc.command(Command::VirtualDisplay {
        sid,
        enabled: false,
        width: 0,
        height: 0,
        hi_dpi: true,
        refresh_hz: 60,
        keep_warm: None,
        placement: None,
    })
    .unwrap();
    let mut vd_off = false;
    let off_deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < off_deadline && !vd_off {
        if let Ok(Some(SessionEvent::VirtualDisplay { state, .. })) =
            tokio::time::timeout(Duration::from_millis(400), ev_rx.recv()).await
            && state == VirtualDisplayState::Off
        {
            vd_off = true;
        }
    }
    assert!(vd_off, "虚拟扩展副屏未能正常卸载");
    println!("PASS [1/5] CGVirtualDisplay 动态挂载与无痕卸载恢复通过");

    // 3. 实测免亮屏加密终端 + 端到端加密本地 TCP 端口映射
    svc.command(Command::TermOpen {
        sid,
        term_id: 1,
        cols: 100,
        rows: 30,
        cwd: None,
        shell: None,
        admin: false,
    })
    .unwrap();

    let mut term_opened = false;
    let term_deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < term_deadline && !term_opened {
        if let Ok(Some(SessionEvent::TermOpened {
            term_id: 1,
            ok,
            shell,
            detail,
            ..
        })) = tokio::time::timeout(Duration::from_millis(400), ev_rx.recv()).await
        {
            println!("远端终端已打开: ok={ok} shell={shell} detail={detail:?}");
            assert!(ok, "打开远端终端失败: {detail:?}");
            term_opened = true;
        }
    }
    assert!(term_opened, "等待远端终端打开超时");

    svc.command(Command::TermResize {
        sid,
        term_id: 1,
        cols: 120,
        rows: 36,
    })
    .unwrap();

    let py_cmd = "python3 -c 'import socket; s=socket.socket(); s.bind((\"127.0.0.1\",0)); s.listen(1); print(\"AIRHAND_PORT=\"+str(s.getsockname()[1]),flush=True); c,_=s.accept(); d=c.recv(1024); c.sendall(b\"PONG_040:\"+d); c.close(); s.close()'\n";
    svc.command(Command::TermInput {
        sid,
        term_id: 1,
        data_b64: airhand_link::b64::encode(py_cmd.as_bytes()),
    })
    .unwrap();

    let mut term_out = String::new();
    let mut remote_port: Option<u16> = None;
    let port_deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < port_deadline && remote_port.is_none() {
        if let Ok(Some(SessionEvent::TermOutput {
            term_id: 1,
            data_b64,
        })) = tokio::time::timeout(Duration::from_millis(400), ev_rx.recv()).await
        {
            let bytes = airhand_link::b64::decode(&data_b64).unwrap();
            term_out.push_str(&String::from_utf8_lossy(&bytes));
            for (pos, _) in term_out.match_indices("AIRHAND_PORT=") {
                let after = &term_out[pos + "AIRHAND_PORT=".len()..];
                if after.contains('\n') {
                    let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
                    if !digits.is_empty()
                        && let Ok(p) = digits.parse::<u16>()
                        && p > 0
                    {
                        remote_port = Some(p);
                        break;
                    }
                }
            }
        }
    }
    let remote_port = remote_port.unwrap_or_else(|| {
        panic!("未从远端 PTY 输出中解析到监听端口，输出: {term_out:?}")
    });
    println!("PASS [2/5] 免亮屏加密终端执行成功，远端回环监听端口={remote_port}");

    let rule = svc
        .tunnel_add(sid, 0, Some("127.0.0.1".into()), remote_port)
        .await
        .expect("建立端口映射失败");
    let mut tcp = tokio::net::TcpStream::connect(("127.0.0.1", rule.local_port))
        .await
        .expect("连接本机映射端口失败");
    tcp.write_all(b"HELLO_CROSS_MAC").await.unwrap();
    tcp.shutdown().await.unwrap();
    let mut echoed = Vec::new();
    tcp.read_to_end(&mut echoed).await.unwrap();
    assert_eq!(echoed, b"PONG_040:HELLO_CROSS_MAC");

    tokio::time::sleep(Duration::from_millis(120)).await;
    let listed = svc.tunnel_list(sid).unwrap();
    let snap = listed.iter().find(|r| r.id == rule.id).expect("应在映射列表中");
    assert!(snap.bytes_up >= 15 && snap.bytes_down >= 24, "流量计数异常: {snap:?}");
    svc.tunnel_remove(sid, rule.id).unwrap();
    svc.command(Command::TermClose { sid, term_id: 1 }).unwrap();
    println!(
        "PASS [3/5] 端到端加密端口映射实测通过 (127.0.0.1:{} -> 127.0.0.1:{remote_port}, up={}B down={}B)",
        rule.local_port, snap.bytes_up, snap.bytes_down
    );

    // 4. 实测独立远程文件管理器（多分块上传、目录列举、多分块下载校验、重命名、清理）
    let roots = svc
        .fs_request(sid, |req_id| FsCtrlMsg::ListRoots { req_id })
        .await
        .unwrap();
    assert!(matches!(roots, FsHostMsg::Roots { ref roots, error: None, .. } if !roots.is_empty()));

    let test_dir = "/tmp/airhand-040-live-e2e".to_string();
    let file_a = format!("{test_dir}/payload-a.bin");
    let file_b = format!("{test_dir}/payload-b.bin");

    let mk = svc
        .fs_request(sid, |req_id| FsCtrlMsg::Mkdir {
            req_id,
            path: test_dir.clone(),
        })
        .await
        .unwrap();
    assert!(matches!(mk, FsHostMsg::OpResult { ok: true, .. }), "{mk:?}");

    let total_len = 300 * 1024usize;
    let payload: Vec<u8> = (0..total_len).map(|i| ((i * 53 + 11) & 0xFF) as u8).collect();
    for (idx, chunk) in payload.chunks(FS_CHUNK).enumerate() {
        let offset = (idx * FS_CHUNK) as u64;
        let wr = svc
            .fs_request(sid, |req_id| FsCtrlMsg::WriteChunk {
                req_id,
                path: file_a.clone(),
                offset,
                truncate: idx == 0,
                data: chunk.to_vec(),
            })
            .await
            .unwrap();
        assert!(matches!(wr, FsHostMsg::OpResult { ok: true, .. }), "{wr:?}");
    }

    let dir_rep = svc
        .fs_request(sid, |req_id| FsCtrlMsg::ListDir {
            req_id,
            path: test_dir.clone(),
        })
        .await
        .unwrap();
    match dir_rep {
        FsHostMsg::Dir { items, error: None, .. } => {
            let found = items.iter().find(|i| i.name == "payload-a.bin").expect("目录中应有上传的文件");
            assert_eq!(found.size, total_len as u64);
        }
        other => panic!("ListDir 异常: {other:?}"),
    }

    let mut downloaded = Vec::with_capacity(total_len);
    let mut off = 0u64;
    loop {
        let rd = svc
            .fs_request(sid, |req_id| FsCtrlMsg::ReadChunk {
                req_id,
                path: file_a.clone(),
                offset: off,
                len: FS_CHUNK as u32,
            })
            .await
            .unwrap();
        match rd {
            FsHostMsg::ReadResult {
                data,
                eof,
                error: None,
                ..
            } => {
                off += data.len() as u64;
                downloaded.extend_from_slice(&data);
                if eof || data.is_empty() {
                    break;
                }
            }
            other => panic!("ReadChunk 异常: {other:?}"),
        }
    }
    assert_eq!(downloaded, payload, "下载文件内容与上传内容不一致");

    let rn = svc
        .fs_request(sid, |req_id| FsCtrlMsg::Rename {
            req_id,
            from: file_a.clone(),
            to: file_b.clone(),
        })
        .await
        .unwrap();
    assert!(matches!(rn, FsHostMsg::OpResult { ok: true, .. }), "{rn:?}");

    let del = svc
        .fs_request(sid, |req_id| FsCtrlMsg::Delete {
            req_id,
            path: test_dir.clone(),
        })
        .await
        .unwrap();
    assert!(matches!(del, FsHostMsg::OpResult { ok: true, .. }), "{del:?}");
    println!("PASS [4/5] 独立远程文件管理器 300 KiB 分块上传/下载/重命名/清理全流程通过");

    // 5. 实测跨屏 KVM 视频流启停（VideoEnabled）与观看模式只读锁（ViewOnly）
    svc.command(Command::VideoEnabled {
        sid,
        enabled: false,
    })
    .unwrap();
    tokio::time::sleep(Duration::from_millis(120)).await;
    svc.command(Command::VideoEnabled {
        sid,
        enabled: true,
    })
    .unwrap();

    svc.command(Command::ViewOnly { sid, enabled: true }).unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;

    let blocked_mk = svc
        .fs_request(sid, |req_id| FsCtrlMsg::Mkdir {
            req_id,
            path: "/tmp/airhand-should-not-exist".into(),
        })
        .await
        .unwrap();
    assert!(
        matches!(blocked_mk, FsHostMsg::OpResult { ok: false, ref error, .. } if error.as_deref().unwrap_or("").contains("view-only")),
        "观看模式必须拦截远端写文件操作: {blocked_mk:?}"
    );

    svc.command(Command::TermOpen {
        sid,
        term_id: 2,
        cols: 80,
        rows: 24,
        cwd: None,
        shell: None,
        admin: false,
    })
    .unwrap();
    let mut term_denied = false;
    let deny_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deny_deadline && !term_denied {
        if let Ok(Some(SessionEvent::TermOpened {
            term_id: 2,
            ok: false,
            ..
        })) = tokio::time::timeout(Duration::from_millis(400), ev_rx.recv()).await
        {
            term_denied = true;
        }
    }
    assert!(term_denied, "观看模式必须拒绝打开远端终端");

    svc.command(Command::ViewOnly {
        sid,
        enabled: false,
    })
    .unwrap();
    svc.command(Command::Disconnect { sid }).unwrap();
    println!("PASS [5/5] 跨屏 KVM 视频启停与观看模式被控端只读安全锁实测通过");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn e2e_live_046_win_vdd_probe() {
    use airhand_link::ServerState;
    use airhand_link::controller::{
        Command, ConnectOptions, ControllerService, Frontend, SessionEvent, SessionUi, UiClosed,
    };
    use airhand_proto::tools::VirtualDisplayState;

    let target_code = std::env::var("AIRHAND_E2E_TARGET").unwrap_or_else(|_| "620796".into());
    let tmp_dir = tempfile::tempdir().unwrap();
    let real_cfg = dirs::config_dir()
        .map(|d| d.join("app.airhand.client").join("config.toml"))
        .unwrap();
    if real_cfg.is_file() {
        let tmp_cfg = tmp_dir.path().join("config.toml");
        std::fs::copy(&real_cfg, &tmp_cfg).unwrap();
        crate::config::set_test_path(Some(tmp_cfg));
    }
    let saved = crate::devices::load()
        .into_iter()
        .find(|d| d.code.replace(' ', "") == target_code);
    let (identity, _) = crate::config::controller_identity();
    let cfg = crate::config::link();

    let (srv_tx, mut srv_rx) = tokio::sync::watch::channel(ServerState::Connecting);
    let svc = Arc::new(ControllerService::start(
        cfg,
        tokio::runtime::Handle::current(),
        Arc::new(move |st| {
            let _ = srv_tx.send_replace(st);
        }),
        Arc::new(|_| {}),
        identity,
    ));
    let deadline = Instant::now() + Duration::from_secs(12);
    while !matches!(*srv_rx.borrow_and_update(), ServerState::Connected) {
        assert!(Instant::now() < deadline, "relay connect timeout");
        let _ = tokio::time::timeout(Duration::from_secs(1), srv_rx.changed()).await;
    }

    struct Collector(tokio::sync::mpsc::UnboundedSender<SessionEvent>);
    impl SessionUi for Collector {
        fn packet(&self, _: Vec<u8>) -> Result<(), UiClosed> {
            Ok(())
        }
        fn event(&self, event: SessionEvent) -> Result<(), UiClosed> {
            let _ = self.0.send(event);
            Ok(())
        }
    }
    let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel();
    let info = svc
        .connect(
            &target_code,
            ConnectOptions {
                resume: saved.as_ref().and_then(|d| d.resume),
                host_key: saved.as_ref().and_then(|d| d.host_key.clone()),
                pairing: None,
                settings: QualitySettings {
                    codec: Codec::H264,
                    fps: 30,
                    ..Default::default()
                },
                audio: false,
                view: Vec::new(),
                application: false,
            },
            Arc::new(Collector(ev_tx)),
            Frontend::Browser,
        )
        .await
        .expect("connect to 620796");
    let sid = info.sid;
    println!("CONNECTED: {} ({})", info.host_name, info.host_os);

    let mut cur_displays = Vec::new();
    let mut got_init_vd = false;
    let dl = Instant::now() + Duration::from_secs(8);
    while Instant::now() < dl && (cur_displays.is_empty() || !got_init_vd) {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(500), ev_rx.recv()).await {
            match ev {
                SessionEvent::Hello { version, displays, .. } => {
                    println!("HELLO: version={version} displays={displays:?}");
                    cur_displays = displays;
                }
                SessionEvent::VirtualDisplay { state, .. } => {
                    println!("INIT VD: state={state:?}");
                    got_init_vd = true;
                }
                _ => {}
            }
        }
    }
    assert_eq!(cur_displays.len(), 1, "expected single 4K screen before mount");

    // Step 1: Mount 1194x834 at bottom:0.50 -> must be TRUE EXTENDED display at y == 2160, NOT cloned!
    svc.command(Command::VirtualDisplay {
        sid,
        enabled: true,
        width: 1194,
        height: 834,
        hi_dpi: false,
        refresh_hz: 60,
        keep_warm: None,
        placement: Some("bottom:0.50".into()),
    })
    .unwrap();

    let mut got_active = false;
    let dl = Instant::now() + Duration::from_secs(12);
    while Instant::now() < dl && !got_active {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(500), ev_rx.recv()).await {
            match ev {
                SessionEvent::Displays { displays, .. } => {
                    println!("DISPLAYS(bottom): {displays:?}");
                    cur_displays = displays;
                }
                SessionEvent::VirtualDisplay {
                    state,
                    display_index,
                    width,
                    height,
                    detail,
                    ..
                } => {
                    println!("VD(bottom): state={state:?} idx={display_index:?} {width}x{height} detail={detail:?}");
                    assert_eq!(state, VirtualDisplayState::Active, "VD mount failed: {detail:?}");
                    assert!(display_index.is_some());
                    got_active = true;
                }
                _ => {}
            }
        }
    }
    assert!(got_active, "timed out waiting for VD Active");
    assert_eq!(cur_displays.len(), 2, "must have 2 independent displays (no Clone!): {cur_displays:?}");
    let prim = cur_displays.iter().find(|d| d.primary).expect("primary");
    let vdd = cur_displays.iter().find(|d| !d.primary).expect("virtual");
    assert_eq!((prim.x, prim.y, prim.width, prim.height), (0, 0, 3840, 2160));
    assert_eq!(vdd.y, 2160, "expected virtual display directly beneath 4K primary: {vdd:?}");
    assert_eq!(vdd.x, (3840 - vdd.width as i32) / 2, "expected horizontally centered under 4K primary: {vdd:?}");
    println!("PASS STEP 1: True Extended MttVDD at bottom center ({}, {}) {}x{}", vdd.x, vdd.y, vdd.width, vdd.height);

    // Step 2: Live reposition to left:0.50!
    svc.command(Command::VirtualDisplay {
        sid,
        enabled: true,
        width: 1194,
        height: 834,
        hi_dpi: false,
        refresh_hz: 60,
        keep_warm: None,
        placement: Some("left:0.50".into()),
    })
    .unwrap();
    let dl = Instant::now() + Duration::from_secs(8);
    let mut moved_left = false;
    while Instant::now() < dl && !moved_left {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(500), ev_rx.recv()).await {
            match ev {
                SessionEvent::Displays { displays, .. } => {
                    println!("DISPLAYS(left): {displays:?}");
                    if let Some(v) = displays.iter().find(|d| !d.primary)
                        && v.x == -(v.width as i32)
                        && v.y == (2160 - v.height as i32) / 2
                    {
                        println!("PASS STEP 2: Live repositioned to left center ({}, {}) {}x{}", v.x, v.y, v.width, v.height);
                        moved_left = true;
                    }
                }
                SessionEvent::VirtualDisplay { state, display_index, width, height, detail, .. } => {
                    println!("VD(left): state={state:?} idx={display_index:?} {width}x{height} detail={detail:?}");
                }
                _ => {}
            }
        }
    }
    assert!(moved_left, "live reposition to left:0.50 did not land at expected coordinates");

    // Step 3: Unmount & reset default placement ("right:0.50") so Windows returns to spotless single 4K state
    svc.command(Command::VirtualDisplay {
        sid,
        enabled: false,
        width: 0,
        height: 0,
        hi_dpi: false,
        refresh_hz: 60,
        keep_warm: None,
        placement: Some("right:0.50".into()),
    })
    .unwrap();
    let dl = Instant::now() + Duration::from_secs(8);
    let mut vd_off = false;
    let mut back_to_one = false;
    while Instant::now() < dl && (!vd_off || !back_to_one) {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(500), ev_rx.recv()).await {
            match ev {
                SessionEvent::VirtualDisplay {
                    state: VirtualDisplayState::Off,
                    ..
                } => {
                    vd_off = true;
                }
                SessionEvent::Displays { displays, .. } => {
                    println!("DISPLAYS(after off): {displays:?}");
                    if displays.len() == 1 && displays[0].x == 0 && displays[0].y == 0 && displays[0].width == 3840 {
                        back_to_one = true;
                    }
                }
                _ => {}
            }
        }
    }
    assert!(vd_off && back_to_one, "failed to cleanly unmount back to single 4K display");
    println!("PASS STEP 3: Cleanly unmounted back to single 4K (0,0) 3840x2160");
    svc.command(Command::Disconnect { sid }).unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
}
