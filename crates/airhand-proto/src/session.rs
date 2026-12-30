//! 会话的控制消息（被控端 ⇄ 控制端，经服务器透传，端到端加密）：带编号的 CBOR 消息（见 [`crate::framing`] 的"兼容规则"）。
//!
//! 画面和声音不在这里：它们各走一条流，用定长头 + 原始数据的媒体包（见 [`crate::media`]）。
//!
//! # 走哪条通道
//!
//! 消息走两条通道（[`crate::SessionLane`]）和控制数据报，编码一样：
//!
//! * **控制数据报**（[`ControllerDatagram`] / [`HostDatagram`]，`crate::datagram::CONTROL`）：Ping / Pong、画面确认、
//!   探测和回声。只看最新值、丢了也不要紧，不用排在流里别的消息后面、也不会被丢了的包挡住（被控端的码率控制、
//!   控制端测的往返时延都靠它们）。丢了的确认由控制端重发（见 [`ControllerDatagram::Ack`]）。直连通着时 Ping、Pong、
//!   确认两条路各发一份（同一个计数，后到的那份被接收端的重放窗口挡掉）；探测和回声只发在要量的那条路上；
//! * **控制**：输入、设置、提示……都很小，要快，不能丢、不能乱序；
//! * **大块**：剪贴板（[`HostMsg::Clipboard`] / [`ControllerMsg::Clipboard`]，最多 1 MiB）、光标图像
//!   （[`HostMsg::CursorImage`]，几十 KB）、剪贴板里的文件的公告和列表（[`crate::files::FileMsg::lane`]）。它们要是和控制消息挤在一条有序的流里，上行 5 Mbps 时一个 1 MiB 的剪贴板
//!   会把后面的消息挡住大约 1.7 秒：确认迟到，被控端的在途帧窗口停住、测到的往返时延变大，自适应码率误判为拥塞；
//!   输入晚到超过 [`INPUT_MAX_AGE`] 还会被当成过时的丢掉。
//!
//! 光标拆成两半：可见性和用哪个形状（[`HostMsg::Cursor`]，很小）走控制通道，形状的图像走大块通道。
//! 形状按槽位和代际引用（[`CursorRef`]），两条通道之间乱序也不会让晚到的旧图像盖掉新的选择。
//!
//! 大块通道的优先级和画面一样（QUIC 轮流发，谁也不独占），比控制、声音低。
//!
//! # 会话开始
//!
//! 控制通道上先做端到端握手（见 [`crate::handshake`]）：双方确认对方的身份，校验会话版本一致，
//! 被控端决定让不让这个控制端连（配对过的、输对了配对码的；只凭控制码进不来）。
//! 画质设置和要不要声音在控制端的介绍里（[`crate::handshake::ControllerIntro`]），被控端一开始就按它建编码器，
//! 不用先按默认设置建一个、等设置到了再重建（硬件编码器初始化就要上百毫秒，还要多发一个关键帧）。
//! 握手之后被控端马上发 [`HostMsg::Hello`]，之后开始发画面。
//!
//! # 鼠标
//!
//! 鼠标有两种发法，光标也有两种显示法，原则是**谁决定光标的位置，就由谁画光标**：
//!
//! * **绝对坐标**（[`InputEvent::MouseMove`]）：控制端的指针在哪里，被控端的光标就在哪里。位置由控制端决定，
//!   光标也就用控制端的本地光标显示（形状是被控端的，见 [`HostMsg::Cursor`]），移动零延迟；
//! * **相对移动**（[`InputEvent::MouseDelta`]）：只说移动了多少，被控端像真鼠标一样注入。光标落在哪里由被控端决定
//!   （指针速度和加速、屏幕边缘、游戏自己把光标拉回原位），控制端不知道，本地光标表示不了它：要看光标，
//!   就让被控端把它画进画面里（[`QualitySettings::draw_cursor`]）。
//!
//! 控制端（控制台）据此有三种鼠标模式：
//!
//! * 自动（默认）：平时发绝对坐标；被控端的光标隐藏了（[`CursorVisibility::Hidden`]，例如游戏里按住右键转视角、
//!   第一人称游戏）时改发相对移动：游戏这时自己把光标拉回原位、只看移动了多少，绝对坐标会和它打架
//!   （视角乱跳、拖到画面边上就转不动了）。光标隐藏着，画面里也就不用有光标；
//! * 桌面：一直发绝对坐标，不管被控端的光标隐藏没有；
//! * 游戏：一直发相对移动，被控端把光标画进画面里（`draw_cursor`），控制端不显示本地光标。
//!   游戏里转视角、点界面都是对方真实的光标，不用看对方的光标隐藏没有，也就不会反复切换。
//!
//! 光标显示着、但已经画在画面里了（[`CursorVisibility::InFrame`]，被控端改用了软件光标，例如 Windows 拖动、
//! 缩放窗口时）：不算隐藏，控制端照常发绝对坐标。本地光标还显示不显示由控制端的用户决定：显示着跟手，
//! 只是和画面里的一起有两个；不显示就只看画面里的（控制台和 Android 的设置里都默认显示）。
//!
//! # 过时的输入
//!
//! 网络卡住的时候，输入会积在路上：控制端的命令队列里、QUIC 的发送缓冲里（断网时往里写不会阻塞）、服务器上。
//! 网络恢复后把它们补发出去，就是在对方电脑上重放一串几秒、几分钟之前的操作。所以每批输入都带着控制端
//! 收到它的时刻（[`ControllerMsg::Input::t`]，和 [`ControllerDatagram::Ping`] 是同一个时钟），比平时晚到超过
//! [`INPUT_MAX_AGE`] 的输入被控端不执行，改成释放所有按键（丢掉的里面可能有松开按键）。
//! 两边的时钟不需要同步，见 `airhand_link::host` 的 `InputClock`。
//!
//! # 直连
//!
//! 会话开始之后（被控端发了 [`HostMsg::Hello`] 之后）被控端发 [`HostMsg::Direct`]（本端的候选地址和直连证书的指纹），
//! 控制端回 [`ControllerMsg::Direct`]（它的），然后两端打洞、建直连（见 crate 说明的"直连"）。这些都在加密的控制通道上：
//! 中转看不到局域网地址，也换不掉证书的指纹。直连断了被控端可以再发一轮（`round` 加 1），控制端按最新的一轮回答。
//! 不想建直连的一端不发（被控端）/ 不回答（控制端）就是了。
//!
//! # 关键帧
//!
//! 控制端要关键帧时带着它收到的最后一帧的序号（[`ControllerMsg::RequestKeyframe::after`]）：被控端在那之后已经发过
//! 关键帧（正在路上）就不再编一个。控制端的几个地方（解码出错、换路时缺了帧、界面刚切回来）各自要、在一个往返里
//! 连着要，被控端也只编一个：关键帧是最大的帧，偏偏又是在网络最差的时候要。
//!
//! # 帧流
//!
//! v10 每帧使用一条 QUIC 单向流，直连和中转使用相同的格式。
//!
//! * 一帧丢了包只卡住它自己那一条流，后面的帧照样到；
//! * 增量帧带着参考帧（[`crate::media`] 的"参考帧"），控制端据此判断哪些帧交得给解码器：缺了参考帧的先留着，
//!   等它补到；
//! * 后面的帧到了、前面的一帧却一直等不到（重传也丢了、路上堵着），控制端发 [`ControllerDatagram::Lost`]，带着它交给
//!   解码器的最后一帧（`decoded`）。被控端放弃在途的、`decoded` 之后的帧（整条流 reset，不再重传过时的数据），
//!   下一帧只参考 `decoded` 和它之前控制端已经有的帧：编码器支持长期参考帧时就参考其中一个长期参考帧（参考帧失效，
//!   比关键帧小得多），不支持就编关键帧。控制端在恢复之前定时重发 `Lost`；被控端收到恢复点已经在路上时的重复请求不再编；
//! * 一直恢复不了（等了一秒多，见 `airhand_link::merge`）就照旧要关键帧（[`ControllerMsg::RequestKeyframe`]，
//!   走控制通道，不会丢）。
//!
//! 控制端每 [`REPORT_EVERY`] 按显示器报告收完的帧数和等重传停顿的帧数，供被控端调整码率。
//!
//! # 麦克风
//!
//! 控制端可以把本机麦克风的声音交给被控端，被控端把它放进一个虚拟麦克风，那台电脑上的程序（会议、语音输入）
//! 就像用着一个本地麦克风。能不能用由被控端的平台和设备决定：
//!
//! * 被控端在 [`HostMsg::Hello`] 之后发 [`HostMsg::Mic`]，说明它现在能不能接（[`MicState`]：平台不支持、
//!   没有虚拟麦克风、需要安装 Steam、准备设备、能接、被别的控制端占着、出错了），之后有变化再发；
//! * 控制端在能接时发 [`ControllerMsg::Mic`] 打开，之后的声音和被控端的声音一样走声音数据报（方向相反，
//!   同样带着之前几包的副本，见 [`crate::media`] 的"声音数据报"）；关掉时也发 [`ControllerMsg::Mic`]。
//!   被控端只在打开着的时候接（同一时刻只给一个控制端，后来的是 [`MicState::Busy`]）；
//! * 被控端没有声音放进去的时候虚拟麦克风里是静音。
//!
//! # 手柄
//!
//! 控制端接着的手柄（游戏手柄、手机的外接手柄）可以插到被控端上：被控端为每个手柄插上一个虚拟的有线
//! Xbox 360 手柄（Windows 经 usbip-win2，Linux 经 vhci-hcd 或 uinput，见 airhand-dock），游戏看到的就是一个真手柄
//! （XInput、DirectInput、SDL、Steam、evdev……）；游戏让它震动，控制端的手柄跟着震。
//!
//! * 被控端在 [`HostMsg::Hello`] 之后发 [`HostMsg::Gamepad`]，说明它现在能不能接（[`GamepadSupport`]：平台不支持、
//!   缺驱动、没有权限、能接、出错了），之后有变化再发。不发的被控端（手机）不能接，控制端也就不发手柄的输入；
//! * 手柄的状态是输入（[`InputEvent::Gamepad`]）：和键盘鼠标一样走控制通道、成批发，过时了换成"释放所有按键"
//!   （被控端把每个虚拟手柄放回原位，不拔掉）。每次发的是这个手柄所有按钮、扳机、摇杆现在的样子（同 XInput 的
//!   `XINPUT_GAMEPAD`），不是变化：中间的合并掉了，被控端照样知道现在怎么样；
//! * 状态只在变了的时候发，被控端放回原位之后按着不动的就没人再说了。所以控制端（`airhand_link` 的命令队列）把不在原位的
//!   手柄每隔一会儿（500 ms）再发一次，自己丢掉了排着的输入时紧接着补上每个手柄现在的样子：网络卡过之后，按着的扳机、
//!   按钮不会一直是松开的。过时的 [`InputEvent::GamepadRemoved`] 被控端照样执行（晚点拔掉不会做错什么，丢掉的话那个虚拟
//!   手柄会一直插着）。界面不再把手柄交给一个会话之前，先让它把手柄放回原位；
//! * 被控端第一次收到第 `pad` 个手柄时插上虚拟手柄；控制端的手柄拔掉了发 [`InputEvent::GamepadRemoved`]，
//!   被控端随之拔掉。会话结束时全部拔掉；会话是断掉的（不是控制端断开的）就等一会儿，同一个控制端重连上来接着用：
//!   网络抖一下，游戏不会弹出"手柄已断开"；
//! * 合并：只有摇杆、扳机变了的相邻几条只留最后一条；按钮变了的不合并（按下又松开不会被合并掉）；
//! * 震动（[`HostMsg::Rumble`]）是被控端发给控制端的状态，每个手柄只留最新的一条，控制端照着震，直到下一条；
//! * 每个控制端插的是自己的虚拟手柄：几个控制端同时连着时各是各的。
//!
//! # 多屏
//!
//! 被控端有好几个显示器时，控制端可以同时看、同时操作其中几个（默认只看一个）。每个显示器是一**路**画面：
//!
//! * 第 `i` 路走画面通道的第 `i` 路（[`crate::SessionLane::Video`]，每一路一条通道、一把密钥、一串计数），
//!   画面包头也带有路号。每一路独立编码、确认和恢复。
//! * 控制端用 [`ControllerMsg::View`] 说看哪几个显示器（第 `i` 项是第 `i` 路），以及每一路按显示的大小要多大的画面
//!   （[`StreamView::max_short`]，和画质设置里的短边上限取较严的）。开始时看哪几个在握手里
//!   （[`crate::handshake::ControllerIntro::view`]，空的是只看主显示器）。被控端最多同时发 [`HostHello::streams`] 路
//!   （不超过 [`crate::MAX_STREAMS`]），多出来的、重复的、不存在的显示器不要。[`ControllerMsg::SelectDisplay`] 是只看一个
//!   显示器的简便说法（这一路的大小只看画质设置）；
//! * 被控端在 [`HostMsg::Displays`] 里告诉控制端现在每一路是哪个显示器（[`HostMsg::Displays::shown`]，显示器插拔时
//!   跟着它走，拔掉了就不要那一路）；
//! * 和画面有关的反馈都带着是第几路：确认（[`ControllerDatagram::Ack::stream`]）、等不到帧了
//!   （[`ControllerDatagram::Lost::stream`]）、收得怎么样（[`ControllerDatagram::Report`]）、要关键帧
//!   （[`ControllerMsg::RequestKeyframe::stream`]）、编码器（[`EncoderInfo::stream`]）；
//! * 绝对坐标的鼠标移动说的是第几路画面上的位置（[`InputEvent::MouseMove::stream`]）。键盘、相对移动和画面无关；
//! * 画质设置（帧率、码率、编码格式……）对每一路分别生效；光标、声音、剪贴板是整个会话一份。
//!
//! 第 0 路编号为 0，省略末尾的路号也表示第 0 路。
//!
//! # 剪贴板里的文件
//!
//! 剪贴板里除了文字还可以是文件：复制时只发清单
//! （[`crate::files::FileMsg::Offer`]），粘贴时才传内容（文件通道 [`crate::SessionLane::File`]），两个方向一样，
//! 见 [`crate::files`]。消息包在 [`HostMsg::Files`] / [`ControllerMsg::Files`] 里，走哪条通道看里面的消息。
//! 文字和文件互相取代：剪贴板里只有最近的一样。

use std::net::SocketAddr;
use std::time::Duration;

use minicbor::{Decode, Encode};
use serde::{Deserialize, Serialize};

use crate::SessionLane;
use crate::cbor::open_enum;
use crate::files::FileMsg;
use crate::tools::{
    FsCtrlMsg, FsHostMsg, TermCtrlMsg, TermHostMsg, TunnelCtrlMsg, TunnelHostMsg,
    VirtualDisplayReply, VirtualDisplayReq,
};

/// 被控端 → 控制端。变体的编号是线上的类型，不能改、不能复用。走哪条通道见模块说明
#[derive(Encode, Decode, Debug, Clone)]
pub enum HostMsg {
    /// 会话开始
    #[n(1)]
    Hello(#[n(0)] HostHello),
    // 2：以前的"等被控端的用户同意"，已经去掉了，编号不再用
    /// 显示器列表或者正在看的显示器变了。
    #[n(4)]
    Displays {
        #[n(0)]
        displays: Vec<DisplayInfo>,
        /// 第 0 路画面是哪个显示器（`displays` 里的序号）
        #[n(1)]
        current: u8,
        /// 每一路画面是哪个显示器：第 `i` 项是第 `i` 路（见模块说明的"多屏"），第 0 项就是 `current`
        #[cbor(n(2), default)]
        shown: Vec<u8>,
    },
    /// 给控制端的提示（例如采集失败）。不认识的提示（对方版本新增的）是 `None`：不显示。发的时候总是 `Some`
    #[n(5)]
    Notice(#[cbor(n(0), with = "crate::cbor::opt", has_nil)] Option<Notice>),
    /// 编码器（重新）创建后通知控制端当前实际使用的编码参数。
    #[n(6)]
    Encoder(#[n(0)] EncoderInfo),
    /// 光标的最新状态：可见性，用哪个形状（`None`：还没有形状）。控制端用本地光标显示该形状（移动零延迟），
    /// 光标隐藏时改用相对移动（见模块说明）。走控制通道，只留最新值。
    /// 形状的图像还没到时先应用可见性，等那一代图像到了再换形状（见 [`HostMsg::CursorImage`]）
    #[n(7)]
    Cursor {
        #[n(0)]
        visibility: CursorVisibility,
        #[n(1)]
        shape: Option<CursorRef>,
    },
    /// 被控端剪贴板文本变化。走大块通道
    #[n(8)]
    Clipboard {
        #[n(0)]
        text: String,
    },
    /// 被控端主动结束会话（例如用户在托盘点了"断开所有控制端"），控制端不应自动重连。
    /// 原因不认识（[`ByeReason::Unknown`]，对方版本新增的）时会话照样结束
    #[n(9)]
    Bye(#[n(0)] ByeReason),
    /// 一个槽位的新图像（之前没发过的形状）。走大块通道；不带可见性，也不选择形状（那是 [`HostMsg::Cursor`] 的事）
    #[n(10)]
    CursorImage {
        #[n(0)]
        reference: CursorRef,
        #[n(1)]
        image: CursorShape,
    },
    /// 被控端的直连候选地址：开始（第 `round` 轮）打洞（见模块说明的"直连"）
    #[n(11)]
    Direct(#[n(0)] DirectOffer),
    /// 被控端现在能不能接控制端的麦克风。Hello 之后发一次，之后有变化再发。
    /// `detail`：出错时给排查问题用的技术信息（英文，同 [`Notice::CaptureFailed`]）
    #[n(12)]
    Mic {
        #[n(0)]
        state: MicState,
        #[n(1)]
        detail: Option<String>,
        /// macOS 被控端系统级虚拟麦克风 HAL 驱动状态（非 macOS 或旧版被控端省略）
        #[cbor(n(2), default, skip_if = "Option::is_none")]
        driver_state: Option<MicDriverState>,
        /// 被控端是否内置可安装/升级的已签名虚拟麦克风驱动包
        #[cbor(n(3), default, skip_if = "is_false")]
        can_install_driver: bool,
    },
    /// 剪贴板里的文件（见模块说明的"剪贴板里的文件"）。
    /// 不认识的（对方版本新增的）是 `None`：跳过
    #[n(13)]
    Files(#[cbor(n(0), with = "crate::cbor::opt", has_nil)] Option<FileMsg>),
    /// 被控端隐私屏（防窥黑屏）的状态。Hello 之后发一次，之后有变化（开关、本机退出、失败）再发。
    /// `detail`：出错时给排查问题用的技术信息（英文，同 [`Notice::CaptureFailed`]）
    #[n(14)]
    Privacy {
        #[n(0)]
        state: PrivacyState,
        #[n(1)]
        detail: Option<String>,
    },
    /// 被控端外放静音（声音仅传给控制端，被控端物理扬声器不出声）的状态。Hello 之后发一次，之后有变化再发。
    #[n(15)]
    HostMute {
        #[n(0)]
        state: HostMuteState,
        #[n(1)]
        detail: Option<String>,
    },
    /// 桌面被控端支持 MCP 扩展（按需无损/高清抓图、系统锁屏状态、窗口枚举与激活、按需读剪贴板、粘贴预暂存）。
    /// Hello 之后紧接着发一次；旧版控制端不认识此消息编号会自动跳过，不影响任何既有客户端。
    #[n(16)]
    McpReady {
        #[n(0)]
        version: u16,
    },
    /// 按需静态抓图结果（回应 [`ControllerMsg::CaptureScreenshot`]）。走大块通道
    #[n(17)]
    Screenshot(#[n(0)] ScreenshotReply),
    /// 被控端系统桌面/锁屏状态（回应 [`ControllerMsg::QuerySystemStatus`]）
    #[n(18)]
    SystemStatus(#[n(0)] SystemStatusReply),
    /// 顶层窗口列表（回应 [`ControllerMsg::ListWindows`]）。走大块通道
    #[n(19)]
    WindowsList {
        #[n(0)]
        req_id: u32,
        #[n(1)]
        windows: Vec<WindowEntry>,
        #[n(2)]
        error: Option<String>,
    },
    /// 激活/置顶窗口结果（回应 [`ControllerMsg::FocusWindow`]）
    #[n(20)]
    FocusWindowResult {
        #[n(0)]
        req_id: u32,
        #[n(1)]
        ok: bool,
        #[n(2)]
        detail: Option<String>,
    },
    /// 按需立即读取被控端剪贴板的结果（回应 [`ControllerMsg::ReadClipboard`]）。走大块通道
    #[n(21)]
    ClipboardContent {
        #[n(0)]
        req_id: u32,
        #[n(1)]
        text: Option<String>,
        #[n(2)]
        error: Option<String>,
        #[cbor(n(3), default)]
        kind: ClipboardKind,
        /// 当 `kind == ClipboardKind::Image` 时附带被控端剪贴板图片的像素尺寸 `(width, height)`
        #[cbor(n(4), default, skip_if = "Option::is_none")]
        image_dims: Option<(u32, u32)>,
    },
    /// 被控端虚拟扩展副屏状态（`Hello` 之后发一次，之后开启/关闭/失败时再发）
    #[n(22)]
    VirtualDisplay(#[n(0)] VirtualDisplayReply),
    /// 免亮屏加密终端消息（不认识的子变体由 `cbor::opt` 解码为 `None` 跳过）
    #[n(23)]
    Term(#[cbor(n(0), with = "crate::cbor::opt", has_nil)] Option<TermHostMsg>),
    /// 端到端加密端口映射消息
    #[n(24)]
    Tunnel(#[cbor(n(0), with = "crate::cbor::opt", has_nil)] Option<TunnelHostMsg>),
    /// 独立双栏远程文件管理器回复
    #[n(25)]
    Fs(#[cbor(n(0), with = "crate::cbor::opt", has_nil)] Option<FsHostMsg>),
    /// 被控端现在能不能接手柄（见模块说明的"手柄"）。Hello 之后发一次，之后有变化再发；不发的被控端不能接。
    /// `detail`：出错时给排查问题用的技术信息（英文，同 [`Notice::CaptureFailed`]）
    #[n(26)]
    Gamepad {
        #[n(0)]
        state: GamepadSupport,
        #[n(1)]
        detail: Option<String>,
    },
    /// 第 `pad` 个手柄的震动：大马达（左，低频）、小马达（右，高频），0-255。照着震，直到下一条；都是 0 是停下。
    /// 走控制通道，每个手柄只留最新值
    #[n(27)]
    Rumble {
        #[n(0)]
        pad: u8,
        #[n(1)]
        large: u8,
        #[n(2)]
        small: u8,
    },
    /// 应用会话：选择时是可选窗口列表，选中后只报告该窗口。first_seq 是该窗口的首帧序号，
    /// 控制和视频通道独立到达，换窗口时不能把上一窗口的在途帧显示在新窗口里。
    #[n(28)]
    Applications {
        #[n(0)]
        state: ApplicationState,
        #[n(1)]
        windows: Vec<AppWindow>,
        #[n(2)]
        first_seq: u32,
        #[n(3)]
        supports_dedicated: Option<bool>,
    },
    /// 被控端检测到本地物理人类接管（移动鼠标/点击/按键）或双击 Esc 紧急停机，主动推送给 MCP 控制端立即中止在途批次。
    #[n(29)]
    McpInterrupt {
        #[n(0)]
        reason: McpInterruptReason,
        #[n(1)]
        seq: u64,
        #[cbor(n(2), default, skip_if = "is_false")]
        read_only_engaged: bool,
    },
    /// 屏幕透明标注叠加层操作回执（回应 [`ControllerMsg::Annotate`]）。
    #[n(30)]
    AnnotateResult {
        #[n(0)]
        req_id: u32,
        #[n(1)]
        ok: bool,
        #[n(2)]
        detail: Option<String>,
    },
    /// 原生 UI 语义树快照回复（回应 [`ControllerMsg::QueryUiTree`]）。走大块通道。
    #[n(31)]
    UiTree(#[n(0)] UiTreeReply),
}

/// id 仅限本次会话和本次列举，不是系统窗口句柄。
#[derive(Encode, Decode, Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AppWindow {
    #[n(0)]
    pub id: u32,
    #[n(1)]
    pub title: String,
    #[n(2)]
    pub width: u32,
    #[n(3)]
    pub height: u32,
    /// 远端窗口所在显示器的缩放百分比（100 = 1.0x，125 = 1.25x，150 = 1.5x，200 = 2.0x）。
    /// 旧版被控端（<= 0.5.20）不带此字段。
    #[n(4)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scale_percent: Option<u16>,
    /// 该窗口当前所处视频流槽位的首帧序号（多窗口应用会话下各路独立过滤在途旧帧）。
    #[cbor(n(5), default, skip_if = "Option::is_none")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_seq: Option<u32>,
}

open_enum! {
    pub enum ApplicationState {
        Choose = 0 => "choose",
        Closed = 1 => "closed",
        Locked = 2 => "locked",
        Active = 3 => "active",
        Inactive = 4 => "inactive",
        Minimized = 5 => "minimized",
        Failed = 6 => "failed",
    }
}

open_enum! {
    /// 被控端能不能接手柄（见模块说明的"手柄"）。不认识的值（对方版本新增的）控制端当作不支持
    pub enum GamepadSupport {
        /// 这台被控端的平台不支持（例如 macOS）
        Unsupported = 0 => "unsupported",
        /// 缺驱动：Windows 没有装 usbip-win2；Linux 既没有 vhci-hcd 也没有 uinput
        NoDriver = 1 => "noDriver",
        /// 没有权限：Linux 上 Airhand 不能用 `/dev/uinput`（也不是 root，用不了 vhci-hcd）
        NoPermission = 2 => "noPermission",
        /// 能接
        Ready = 3 => "ready",
        /// 插不上（detail 给出原因），下次用到手柄时被控端再试
        Failed = 4 => "failed",
    }
}

/// 控制端最多同时插这么多个手柄（XInput 只有 4 个位置）
pub const MAX_GAMEPADS: u8 = 4;

/// 手柄的按钮：XInput 的 `XINPUT_GAMEPAD_*` 位（[`InputEvent::Gamepad::buttons`]）
pub mod gamepad_buttons {
    pub const DPAD_UP: u16 = 0x0001;
    pub const DPAD_DOWN: u16 = 0x0002;
    pub const DPAD_LEFT: u16 = 0x0004;
    pub const DPAD_RIGHT: u16 = 0x0008;
    pub const START: u16 = 0x0010;
    pub const BACK: u16 = 0x0020;
    pub const LEFT_THUMB: u16 = 0x0040;
    pub const RIGHT_THUMB: u16 = 0x0080;
    pub const LEFT_SHOULDER: u16 = 0x0100;
    pub const RIGHT_SHOULDER: u16 = 0x0200;
    /// 西瓜键（Xbox 键、PS 键、主页键）
    pub const GUIDE: u16 = 0x0400;
    pub const A: u16 = 0x1000;
    pub const B: u16 = 0x2000;
    pub const X: u16 = 0x4000;
    pub const Y: u16 = 0x8000;
}

open_enum! {
    /// 被控端剪贴板当前承载的内容种类（0 为 `< 0.3.9` 旧版被控端省略该字段时的默认回退值）
    #[derive(Default)]
    pub enum ClipboardKind {
        #[default]
        Legacy = 0 => "legacy",
        Empty = 1 => "empty",
        Text = 2 => "text",
        Files = 3 => "files",
        Other = 4 => "other",
        Image = 5 => "image",
    }
}

open_enum! {
    /// 被控端外放静音的状态。不认识的值（对方版本新增的）控制端当作不支持
    pub enum HostMuteState {
        /// 这台被控端的平台或系统版本不支持（Linux、Android、macOS 14.2 以下）
        Unsupported = 0 => "unsupported",
        /// 支持，当前未静音（被控端正常外放）
        Off = 1 => "off",
        /// 当前已静音被控端外放（声音仅传给控制端）
        On = 2 => "on",
        /// 开启失败，`detail` 给出原因
        Failed = 3 => "failed",
        /// Windows 端未检测到可用的虚拟扬声器（如 VB-Cable），无法在静音外放的同时采集声音
        NeedsVirtualAudio = 4 => "needsVirtualAudio",
    }
}

open_enum! {
    /// 被控端隐私屏（防窥黑屏）的状态。不认识的值（对方版本新增的）控制端当作不支持
    pub enum PrivacyState {
        /// 这台被控端的平台或系统版本不支持（Linux、Android、Windows 10 2004 以下）
        Unsupported = 0 => "unsupported",
        /// 支持，当前未开启
        Off = 1 => "off",
        /// 当前已开启（本机物理屏幕黑屏，远端照常可见）
        On = 2 => "on",
        /// 开启失败，`detail` 给出原因
        Failed = 3 => "failed",
    }
}

open_enum! {
    /// 被控端的虚拟麦克风（见模块说明的"麦克风"）。不认识的值（对方版本新增的）控制端当作接不了
    pub enum MicState {
        /// 这台被控端的平台还不支持
        Unsupported = 0 => "unsupported",
        /// 支持，但没有可用的虚拟麦克风。Windows 被控端可以在打开转发时从 Steam 安装驱动
        NoDevice = 1 => "noDevice",
        /// 能接：控制端打开麦克风之后，声音放进虚拟麦克风
        Ready = 2 => "ready",
        /// 另一个控制端正在用它（同一时刻只给一个）
        Busy = 3 => "busy",
        /// 打不开（例如被别的程序独占了），被控端在重试
        Failed = 4 => "failed",
        /// Windows 上既没有可用的设备，也没找到 Steam
        SteamMissing = 5 => "steamMissing",
        /// 正在打开设备、安装驱动或等 Windows 发布声音端点
        Preparing = 6 => "preparing",
        /// Steam 在，但驱动包不可用、安装失败或设备没有出现。detail 给出原因
        SetupFailed = 7 => "setupFailed",
    }
}

open_enum! {
    /// macOS 被控端系统级虚拟麦克风 HAL 驱动（`AirhandAudio.driver`）状态。
    /// 仅在 `Ready` 时开麦可自动切换系统默认输入；其余状态走零安装 `CATap` 兼容模式（不切系统默认输入）。
    /// 不认识的值（对方版本新增的）控制端忽略。
    pub enum MicDriverState {
        /// 兼容版本已加载且当前进程满足 HAL 签名准入，开麦自动切换系统默认麦克风
        Ready = 0 => "ready",
        /// 尚未安装系统级 HAL 驱动（或当前构建未满足 HAL 签名准入），仅启用 CATap 兼容模式
        NotInstalled = 1 => "not_installed",
        /// 已安装的驱动版本低于当前所需或内置版本（如 `v1.0.0`），已回退 CATap 兼容模式
        Outdated = 2 => "outdated",
        /// 驱动文件已写入磁盘，需重载 CoreAudio 音频服务后生效
        PendingReload = 3 => "pending_reload",
    }
}

/// 一端的直连候选地址和证书（见模块说明的"直连"）
#[derive(Encode, Decode, Debug, Clone, PartialEq, Eq)]
pub struct DirectOffer {
    /// 第几轮（被控端发起，从 1 开始；控制端回答时照抄）
    #[n(0)]
    pub round: u32,
    /// 本端的地址：服务器看到的公网地址、局域网地址……（最多 [`MAX_DIRECT_ADDRS`] 个）
    #[n(1)]
    pub addrs: Vec<SocketAddr>,
    /// 本端直连用的 TLS 证书（临时生成的、自签名的）的 SHA-256：对面只认它
    #[cbor(n(2), with = "minicbor::bytes")]
    pub cert: [u8; 32],
}

/// [`DirectOffer`] 里最多这么多个地址（多出来的不用）
pub const MAX_DIRECT_ADDRS: usize = 8;

impl HostMsg {
    /// 这条消息走哪条通道（见模块说明的"走哪条通道"）
    pub fn lane(&self) -> SessionLane {
        match self {
            HostMsg::Files(Some(m)) => m.lane(),
            HostMsg::Term(Some(m)) => m.lane(),
            HostMsg::Tunnel(Some(m)) => m.lane(),
            HostMsg::Fs(Some(m)) => m.lane(),
            HostMsg::CursorImage { .. }
            | HostMsg::Clipboard { .. }
            | HostMsg::Screenshot(_)
            | HostMsg::WindowsList { .. }
            | HostMsg::ClipboardContent { .. }
            | HostMsg::UiTree(_) => SessionLane::Bulk,
            HostMsg::Files(None)
            | HostMsg::Term(None)
            | HostMsg::Tunnel(None)
            | HostMsg::Fs(None) => SessionLane::Control,
            HostMsg::Hello(_)
            | HostMsg::Displays { .. }
            | HostMsg::Notice(_)
            | HostMsg::Encoder(_)
            | HostMsg::Cursor { .. }
            | HostMsg::Bye(_)
            | HostMsg::Direct(_)
            | HostMsg::Mic { .. }
            | HostMsg::Privacy { .. }
            | HostMsg::HostMute { .. }
            | HostMsg::McpReady { .. }
            | HostMsg::SystemStatus(_)
            | HostMsg::FocusWindowResult { .. }
            | HostMsg::VirtualDisplay(_)
            | HostMsg::Gamepad { .. }
            | HostMsg::Rumble { .. }
            | HostMsg::Applications { .. }
            | HostMsg::McpInterrupt { .. }
            | HostMsg::AnnotateResult { .. } => SessionLane::Control,
        }
    }
}

/// 第 0 路（只看一个显示器时）的这一项不写进线上的数组（见模块说明的"多屏"）
pub(crate) fn is_zero(v: &u8) -> bool {
    *v == 0
}

pub(crate) fn is_zero_u16(v: &u16) -> bool {
    *v == 0
}

/// 被控端给控制端的提示。
///
/// 发送的是类型而不是文字：控制端按**自己的**界面语言显示，不会出现对方电脑的语言；
/// 怎么解决（例如去哪里授权）因平台而异，由控制端按 [`HostHello::platform`] 说明。
/// 会自动恢复的问题成对出现（`XxxFailed` / `XxxRecovered`）：恢复时控制端撤下之前的提示，`XxxRecovered` 本身不显示。
#[derive(Encode, Decode, Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    /// 被控端没有可以采集的显示器
    #[n(0)]
    NoDisplays,
    /// 被控端是 Wayland 桌面：只能采集和操作 X11（XWayland）程序
    #[n(1)]
    Wayland,
    /// 屏幕采集失败（被控端会自动重试）。`detail` 是给排查问题用的技术信息：英文，
    /// 不含操作系统按本地语言给出的错误说明（Windows 只带 HRESULT 错误码）。
    /// 缺少系统权限不算采集失败，用 [`Notice::MissingPermissions`] 说明。
    #[n(2)]
    CaptureFailed {
        #[n(0)]
        detail: String,
    },
    /// 屏幕采集恢复正常（之前发过 [`Notice::CaptureFailed`]）。
    #[n(3)]
    CaptureRecovered,
    /// 无法采集声音（被控端会自动重试），只发给开着声音的控制端。`detail` 同 [`Notice::CaptureFailed`]。
    /// 缺少系统权限时不发（已经用 [`Notice::MissingPermissions`] 说明）。
    #[n(4)]
    AudioFailed {
        #[n(0)]
        detail: String,
    },
    /// 声音采集恢复正常（之前发过 [`Notice::AudioFailed`]）。
    #[n(5)]
    AudioRecovered,
    /// 被控端缺少只能由那台设备的用户授予的权限：`screen` 缺了就没有画面和声音，`input` 缺了就不能操作。
    /// macOS 是"系统设置 → 隐私与安全性"里的"屏幕与系统录音"和"辅助功能"；Android 是 Airhand 的
    /// "远程操作"（无障碍服务），屏幕录制在开始共享时已经同意过，不会缺。
    ///
    /// 会话开始时缺少权限就发一次，之后权限有变化再发；两项都为 false 表示已经全部授予，
    /// 控制端据此撤下之前的提示。
    #[n(6)]
    MissingPermissions {
        #[n(0)]
        screen: bool,
        #[n(1)]
        input: bool,
    },
    /// 被控端本机用户通过紧急退出方式（快捷键或托盘菜单）关闭了隐私屏
    #[n(7)]
    PrivacyLocalExit,
    /// macOS 被控端系统隐私授权弹窗（`UserNotificationCenter`）拦截了第三方远控的左键点击
    #[n(8)]
    ProtectedSystemPrompt,
}

open_enum! {
    /// 被控端结束会话的原因
    pub enum ByeReason {
        /// 被控端的用户断开了所有控制端
        Kicked = 0 => "kicked",
        /// 被控端的用户更换了控制码（所有控制端随之断开）
        CodeChanged = 1 => "codeChanged",
        // 2–4：以前请本机用户同意时的拒绝 / 没人回答 / 请求太多，已经去掉了，编号不再用
    }
}

open_enum! {
    /// 被控端的光标显示成什么样（见模块说明的"鼠标"）。
    /// 不认识的值（对方版本新增的）控制端按 `Shown` 对待：照常显示本地光标、发绝对坐标
    pub enum CursorVisibility {
        /// 隐藏了（游戏里转视角等）：控制端改发相对移动
        Hidden = 0 => "hidden",
        /// 显示着：控制端用本地光标显示它的形状
        Shown = 1 => "shown",
        /// 显示着，已经画在画面里了（软件光标）：控制端照常发绝对坐标，本地光标显示不显示看控制端的设置
        InFrame = 2 => "inFrame",
    }
}

/// 控制端按槽位缓存光标形状，最多这么多个。动画光标（例如忙碌时的转圈）反复用到同几个形状，
/// 被控端只在控制端还没有它时发图像，之后只发引用。哪个槽位放什么由被控端决定（控制端照做），
/// 两边不会对不上。槽位只在一个会话里有效
pub const CURSOR_SLOTS: u8 = 32;

/// 槽位 `slot`（`< CURSOR_SLOTS`）里的第 `generation` 代图像。槽位复用时代际变大：
/// 跨通道晚到的旧图像认得出来，不会盖掉新的
#[derive(Encode, Decode, Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorRef {
    #[n(0)]
    pub slot: u8,
    #[n(1)]
    pub generation: u64,
}

#[derive(Encode, Decode, Debug, Clone, PartialEq, Hash)]
pub struct CursorShape {
    #[n(0)]
    pub width: u16,
    #[n(1)]
    pub height: u16,
    #[n(2)]
    pub hot_x: u16,
    #[n(3)]
    pub hot_y: u16,
    /// RGBA8，非预乘
    #[cbor(n(4), with = "minicbor::bytes")]
    pub rgba: Vec<u8>,
}

/// 被控端实际在用的编码器。JSON（Android 的 Kotlin 报给 Rust 的）是 camelCase
#[derive(Encode, Decode, Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct EncoderInfo {
    #[n(0)]
    pub codec: Codec,
    /// 例如 "NVIDIA H.264 Encoder MFT" / "OpenH264"
    #[n(1)]
    pub name: String,
    #[n(2)]
    pub hardware: bool,
    #[n(3)]
    pub width: u32,
    #[n(4)]
    pub height: u32,
    /// 第几路画面的编码器（见模块说明的"多屏"）
    #[cbor(n(5), skip_if = "is_zero")]
    #[serde(default, skip_serializing_if = "is_zero")]
    pub stream: u8,
    /// 是否正在使用 4:4:4 全色度编码（false 时省略，向后兼容旧版本）
    #[cbor(n(6), skip_if = "is_false")]
    #[serde(default, skip_serializing_if = "is_false")]
    pub chroma_444: bool,
}

#[derive(Encode, Decode, Debug, Clone)]
pub struct HostHello {
    #[n(0)]
    pub hostname: String,
    /// 操作系统的名称和版本，仅用于展示（例如 "Windows 11 Pro 24H2"、"Android 15"）
    #[n(1)]
    pub os: String,
    #[n(2)]
    pub version: String,
    #[n(3)]
    pub displays: Vec<DisplayInfo>,
    /// 第 0 路画面是哪个显示器（`displays` 里的序号）
    #[n(4)]
    pub current_display: u8,
    /// 被控端可用的编码格式（硬件或软件）。控制端不认识的（`Unknown`）不用管
    #[n(5)]
    pub codecs: Vec<Codec>,
    /// 被控端是什么平台：控制端据此选择默认的操作方式、快捷键，以及提示里的说法
    #[n(6)]
    pub platform: Platform,
    /// 能接收多点触摸（[`InputEvent::Touch`]）
    #[n(7)]
    pub touch: bool,
    /// 支持的系统操作（[`InputEvent::System`]），控制端只显示这些。控制端不认识的（`Unknown`）不显示
    #[n(8)]
    pub actions: Vec<SystemAction>,
    /// 每一路画面是哪个显示器（见 [`HostMsg::Displays::shown`]）
    #[cbor(n(9), default)]
    pub shown: Vec<u8>,
    /// 最多能同时发几路画面（同时看几个显示器，见模块说明的"多屏"）。不超过 [`crate::MAX_STREAMS`]；0 和 1 一样：
    /// 只能看一个
    #[cbor(n(10), default)]
    pub streams: u8,
    /// 被控端主物理网卡的 MAC 地址（如 `"AA:BB:CC:DD:EE:FF"`，优先有线以太网），供控制端自动保存用于 WOL 唤醒
    #[cbor(n(11), default)]
    pub mac: Option<String>,
    /// 被控端硬件编码器是否支持 HEVC 4:4:4 全色度编码
    #[cbor(n(12), default, skip_if = "is_false")]
    pub chroma_444: bool,
    /// 被控端是否支持原生压感笔注入（[`InputEvent::Stylus`]），用于 iPad Apple Pencil 无线扩展副屏
    #[cbor(n(13), default, skip_if = "is_false")]
    pub stylus: bool,
    /// 被控端是否支持发送独立的宿主光标位置数据报（[`HostDatagram::CursorPos`]），用于高刷 GPU 叠加层
    #[cbor(n(14), default, skip_if = "is_false")]
    pub cursor_pos: bool,
}

impl HostHello {
    /// 最多能同时看几个显示器（至少 1 个，不超过 [`crate::MAX_STREAMS`]）
    pub fn max_streams(&self) -> u8 {
        self.streams.clamp(1, crate::MAX_STREAMS)
    }
}

/// 一路画面看哪个显示器（[`ControllerMsg::View`]，见模块说明的"多屏"）。JSON（界面传来的）是 camelCase
#[derive(Encode, Decode, Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct StreamView {
    /// 显示器的序号（[`DisplayInfo::index`]）
    #[n(0)]
    pub display: u8,
    /// 这一路画面的短边上限：控制端按它显示的大小算的（0 = 不限）。被控端和画质设置里的
    /// [`QualitySettings::max_short`] 取较严的
    #[cbor(n(1), default)]
    #[serde(default)]
    pub max_short: u16,
}

impl StreamView {
    /// 第 `display` 个显示器，大小只看画质设置
    pub fn display(display: u8) -> Self {
        Self {
            display,
            max_short: 0,
        }
    }
}

/// 两个短边上限取较严的（0 = 不限）
pub fn stricter_short(a: u16, b: u16) -> u16 {
    match (a, b) {
        (0, x) | (x, 0) => x,
        (a, b) => a.min(b),
    }
}

open_enum! {
    /// 被控端的平台。控制端不认识的（对方版本新增的平台）当作一台普通的电脑（[`Platform::or_linux`]）
    pub enum Platform {
        Windows = 0 => "windows",
        Mac = 1 => "mac",
        Linux = 2 => "linux",
        Android = 3 => "android",
    }
}

impl Platform {
    /// 不认识的平台当作 Linux：一台普通的电脑（只有鼠标键盘、按通用的快捷键）
    pub fn or_linux(self) -> Self {
        if self.is_known() {
            self
        } else {
            Platform::Linux
        }
    }
}

open_enum! {
    /// 系统操作：手机上的导航键和系统界面（不是键盘上的按键，被控端用系统自己的方式执行）
    pub enum SystemAction {
        Back = 0 => "back",
        Home = 1 => "home",
        Recents = 2 => "recents",
        Notifications = 3 => "notifications",
        QuickSettings = 4 => "quickSettings",
        Screenshot = 5 => "screenshot",
        LockScreen = 6 => "lockScreen",
        PowerMenu = 7 => "powerMenu",
        VolumeUp = 8 => "volumeUp",
        VolumeDown = 9 => "volumeDown",
    }
}

#[derive(Encode, Decode, Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct DisplayInfo {
    #[n(0)]
    pub index: u8,
    #[n(1)]
    pub name: String,
    #[n(2)]
    pub x: i32,
    #[n(3)]
    pub y: i32,
    #[n(4)]
    pub width: u32,
    #[n(5)]
    pub height: u32,
    #[n(6)]
    pub primary: bool,
}

open_enum! {
    /// 视频编码格式。控制端统一使用 WebCodecs（GPU 硬件解码）。编号和媒体包头里的一样（见 [`crate::media`]）
    #[derive(Default)]
    pub enum Codec {
        /// H.264 Annex-B：兼容性最好，支持软件编码兜底
        #[default]
        H264 = 0 => "h264",
        /// H.265/HEVC Annex-B：同画质约节省 30~40% 带宽（需要硬件编码器）
        H265 = 1 => "h265",
        /// AV1 OBU：同画质约节省 40~50% 带宽（需要较新的 GPU）
        AV1 = 2 => "av1",
    }
}

impl Codec {
    /// 不认识的格式换成 H.264（谁都支持的）
    pub fn or_h264(self) -> Self {
        if self.is_known() { self } else { Codec::H264 }
    }
}

open_enum! {
    /// 控制端请求的远程电源操作。不认识的值（对方版本新增的）被控端忽略
    pub enum PowerAction {
        /// 锁屏
        Lock = 0 => "lock",
        /// 睡眠
        Sleep = 1 => "sleep",
        /// 重启
        Reboot = 2 => "reboot",
        /// 关机
        Shutdown = 3 => "shutdown",
    }
}

/// 控制端 → 被控端。变体的编号是线上的类型，不能改、不能复用。走哪条通道见模块说明
#[derive(Encode, Decode, Debug, Clone)]
pub enum ControllerMsg {
    /// 批量输入事件（鼠标移动会被合并）。不认识的事件（对方版本新增的）被控端跳过，同一批里的其它照常执行。
    ///
    /// `t`：控制端收到这批输入的时刻（微秒，和 [`ControllerDatagram::Ping::t`] 同一个时钟）。
    /// 被控端据此丢掉晚到太久的输入（见模块说明的"过时的输入"）
    #[n(1)]
    Input {
        #[n(0)]
        t: u64,
        #[cbor(n(1), with = "crate::cbor::open_vec")]
        events: Vec<InputEvent>,
    },
    /// 画质设置变了（开始时的设置在握手里，见 [`crate::handshake::ControllerIntro`]）
    #[n(3)]
    Settings(#[n(0)] QualitySettings),
    /// 要一个关键帧。`after`：控制端收到的这一路的最后一帧的序号（还没收到过时为 0），被控端在这之后发过关键帧就不再编
    /// （见模块说明的"关键帧"）
    #[n(4)]
    RequestKeyframe {
        #[n(0)]
        after: u32,
        /// 第几路画面（见模块说明的"多屏"）
        #[cbor(n(1), skip_if = "is_zero")]
        stream: u8,
    },
    /// 只看第 `index` 个显示器（[`ControllerMsg::View`] 的简便说法，这一路的大小只看画质设置）
    #[n(5)]
    SelectDisplay {
        #[n(0)]
        index: u8,
    },
    /// 控制端剪贴板文本变化。走大块通道
    #[n(7)]
    Clipboard {
        #[n(0)]
        text: String,
    },
    /// 开启/关闭被控端声音（开始时开不开在握手里，见 [`crate::handshake::ControllerIntro`]）
    #[n(8)]
    Audio {
        #[n(0)]
        enabled: bool,
    },
    /// 控制端的直连候选地址，回答 [`HostMsg::Direct`]（见模块说明的"直连"）
    #[n(9)]
    Direct(#[n(0)] DirectOffer),
    /// 打开 / 关闭控制端的麦克风；打开之后的声音走声音数据报。
    #[n(10)]
    Mic {
        #[n(0)]
        enabled: bool,
    },
    /// 看哪几个显示器：第 `i` 项是第 `i` 路画面（见模块说明的"多屏"）。空的是只看主显示器
    #[n(11)]
    View {
        #[n(0)]
        streams: Vec<StreamView>,
    },
    /// 剪贴板里的文件（见模块说明的"剪贴板里的文件"）。
    /// 不认识的（对方版本新增的）是 `None`：跳过
    #[n(12)]
    Files(#[cbor(n(0), with = "crate::cbor::opt", has_nil)] Option<FileMsg>),
    /// 开启 / 关闭被控端隐私屏（防窥黑屏）
    #[n(13)]
    Privacy {
        #[n(0)]
        enabled: bool,
    },
    /// 请求被控端执行远程电源操作（锁屏 / 睡眠 / 重启 / 关机）
    #[n(14)]
    Power {
        #[n(0)]
        action: PowerAction,
    },
    /// 控制端断开会话时自动锁屏开关
    #[n(15)]
    LockOnDisconnect {
        #[n(0)]
        enabled: bool,
    },
    /// 开启 / 关闭被控端外放静音（声音仅传给控制端，被控端扬声器不出声）
    #[n(16)]
    HostMute {
        #[n(0)]
        enabled: bool,
    },
    /// 启停连续视频编码管线（MCP 会话收到 `McpReady` 后可关闭连续视频编码，仅保留防息屏和按需抓图）
    #[n(17)]
    SetVideoEnabled {
        #[n(0)]
        enabled: bool,
    },
    /// 请求被控端按需截取当前或指定显示器的静态画面（原画裁剪/缩放编码）
    #[n(18)]
    CaptureScreenshot(#[n(0)] ScreenshotRequest),
    /// 查询被控端当前桌面/锁屏/UAC/CapsLock/托盘就绪状态
    #[n(19)]
    QuerySystemStatus {
        #[n(0)]
        req_id: u32,
    },
    /// 枚举被控端当前交互桌面的顶层窗口列表
    #[n(20)]
    ListWindows {
        #[n(0)]
        req_id: u32,
    },
    /// 将指定句柄的窗口恢复并激活到前台
    #[n(21)]
    FocusWindow {
        #[n(0)]
        req_id: u32,
        #[n(1)]
        hwnd: u64,
    },
    /// 按需立即读取被控端当前的文本剪贴板内容
    #[n(22)]
    ReadClipboard {
        #[n(0)]
        req_id: u32,
    },
    /// 声明当前会话为 MCP 自动化会话并同步只读观测锁状态（仅在收到 `McpReady.version >= 2` 后发送）
    #[n(23)]
    SetMcpSession {
        #[n(0)]
        read_only: bool,
        /// 仅在显式解除双击 Esc 硬急停时为 `true`；常规重申或恢复软接管时为 `false`，不得静默覆盖硬急停锁存。
        #[cbor(n(1), default, skip_if = "is_false")]
        clear_emergency: bool,
    },
    /// MCP 拟人化粘贴专用的瞬态剪贴板写/清操作（`Some(text)` 写入，`None` 清空；抑制对其他远控会话的剪贴板回声广播）
    #[n(24)]
    TransientClipboard {
        #[n(0)]
        text: Option<String>,
    },
    /// 控制端切换观看模式（旁观防误触：开启时被控端释放已按下按键并拒绝一切输入与写操作）
    #[n(25)]
    SetViewOnly {
        #[n(0)]
        view_only: bool,
    },
    /// 请求开启、调整或关闭被控端的按需虚拟扩展副屏
    #[n(26)]
    VirtualDisplay(#[n(0)] VirtualDisplayReq),
    /// 免亮屏加密终端控制与输入
    #[n(27)]
    Term(#[cbor(n(0), with = "crate::cbor::opt", has_nil)] Option<TermCtrlMsg>),
    /// 端到端加密端口映射控制与数据帧
    #[n(28)]
    Tunnel(#[cbor(n(0), with = "crate::cbor::opt", has_nil)] Option<TunnelCtrlMsg>),
    /// 独立双栏远程文件管理器请求
    #[n(29)]
    Fs(#[cbor(n(0), with = "crate::cbor::opt", has_nil)] Option<FsCtrlMsg>),
    /// 跨屏键鼠直控辅助：请求 Windows 笔记本被控端临时切到自带内置屏显示（退出或断开时自动恢复原外接屏拓扑）
    #[n(30)]
    HostInternalDisplay {
        #[n(0)]
        enabled: bool,
    },
    /// 只适用于应用会话。None 停止采集并重新列举；再次选择当前窗口将其还原、激活。
    #[n(31)]
    Application {
        #[n(0)]
        id: Option<u32>,
        #[n(1)]
        dedicated: Option<bool>,
    },
    /// 在被控端屏幕绘制或清除免截屏透明标注叠加层（圈选/高亮框/箭头/气泡文字）。
    #[n(32)]
    Annotate(#[n(0)] AnnotationRequest),
    /// 抓取被控端前景或指定窗口的轻量原生 UI 语义树（macOS AX / Windows UIA）。
    #[n(33)]
    QueryUiTree(#[n(0)] UiTreeRequest),
    /// 跨屏键鼠直控（Flow 2.0）切屏瞬间发出的非阻塞粘贴栅栏信号（控制通道先行，随后大块通道送达剪贴板）。
    #[n(34)]
    ClipSyncBegin {
        #[n(0)]
        seq: u64,
    },
    /// 请求远端 macOS 被控端一键安装、升级或重载虚拟麦克风驱动（将在被控端桌面弹出系统管理员授权框）。
    #[n(35)]
    SetupMicDriver,
    /// 应用会话：仅关闭指定的活跃远端子窗口，不断开主应用会话。
    #[n(36)]
    CloseApplicationWindow {
        #[n(0)]
        id: u32,
    },
}

impl ControllerMsg {
    pub fn lane(&self) -> SessionLane {
        match self {
            Self::Files(Some(m)) => m.lane(),
            Self::Term(Some(m)) => m.lane(),
            Self::Tunnel(Some(m)) => m.lane(),
            Self::Fs(Some(m)) => m.lane(),
            Self::Files(None) | Self::Term(None) | Self::Tunnel(None) | Self::Fs(None) => {
                SessionLane::Control
            }
            Self::Clipboard { .. } | Self::TransientClipboard { .. } => SessionLane::Bulk,
            Self::Input { .. }
            | Self::Settings(_)
            | Self::RequestKeyframe { .. }
            | Self::SelectDisplay { .. }
            | Self::View { .. }
            | Self::Audio { .. }
            | Self::Direct(_)
            | Self::Mic { .. }
            | Self::Privacy { .. }
            | Self::Power { .. }
            | Self::LockOnDisconnect { .. }
            | Self::HostMute { .. }
            | Self::SetVideoEnabled { .. }
            | Self::CaptureScreenshot(_)
            | Self::QuerySystemStatus { .. }
            | Self::ListWindows { .. }
            | Self::FocusWindow { .. }
            | Self::ReadClipboard { .. }
            | Self::SetMcpSession { .. }
            | Self::SetViewOnly { .. }
            | Self::VirtualDisplay(_)
            | Self::HostInternalDisplay { .. }
            | Self::Application { .. }
            | Self::Annotate(_)
            | Self::QueryUiTree(_)
            | Self::ClipSyncBegin { .. }
            | Self::SetupMicDriver
            | Self::CloseApplicationWindow { .. } => SessionLane::Control,
        }
    }
}

/// 控制端 → 被控端的控制数据报（见模块说明的"走哪条通道"）。变体的编号不能改、不能复用
#[derive(Encode, Decode, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControllerDatagram {
    /// 每秒一次，被控端回 [`HostDatagram::Pong`]（也是保活）。`t` 是控制端的时钟（微秒），被控端也用它估算输入晚到了多久
    #[n(0)]
    Ping {
        #[n(0)]
        t: u64,
    },
    /// 界面收到了第 `seq` 帧（累积确认），用于被控端的在途控制和码率控制（防止延迟堆积）。
    ///
    /// `arrived`：这一帧的到达时刻（控制端的时钟，微秒，和 [`ControllerDatagram::Ping::t`] 同一个时钟）：
    /// 它开始从网络上到达（第一个字节、第一块到了）和前一帧交出去这两个时刻里晚的那个，也就是画面是一条有序流时
    /// 读到它的长度前缀的时刻（前面的帧在等重传时它也算晚到，见 `airhand_link::merge` 的"到达时刻"）。
    /// 确认要等界面收到才发，往返时延里混着界面那一段；到达时刻只算网络：被控端拿它减去自己的发送时刻，
    /// 两边时钟之差是常数，变化的部分就是路上的排队（这一帧自己要传多久不算在里面），两次到达之间收到的字节数
    /// 就是交付速率。
    ///
    /// 数据报会丢：丢的要是最后一个（画面停了，或者被控端的在途帧满了、正等着它），被控端就一直等。所以控制端在没有
    /// 新的确认时把最近的一个重发几次，之后随每次 Ping 再发一次；被控端收到重复的确认什么也不做
    #[n(1)]
    Ack {
        #[n(0)]
        seq: u32,
        #[n(1)]
        arrived: u64,
        /// 第几路画面（见模块说明的"多屏"）：每一路各自确认
        #[cbor(n(2), skip_if = "is_zero")]
        stream: u8,
    },
    /// 回答 [`HostDatagram::Probe`]：`t` 原样带回，从收到探测的那条路发回去
    #[n(2)]
    Echo {
        #[n(0)]
        t: u64,
    },
    /// 等不到一帧了（见模块说明的"帧流"）：控制端交给解码器的最后一帧是第 `decoded` 帧（还没有时为 0），
    /// 被控端从控制端有的参考帧恢复，控制端在恢复之前定时重报。
    #[n(3)]
    Lost {
        #[n(0)]
        decoded: u32,
        /// 第几路画面（见模块说明的"多屏"）：只恢复这一路
        #[cbor(n(1), skip_if = "is_zero")]
        stream: u8,
    },
    /// 最近一个报告周期内该路帧流的交付情况，供被控端调整码率。
    #[n(4)]
    Report {
        #[n(0)]
        report: VideoReport,
        #[cbor(n(1), skip_if = "is_zero")]
        stream: u8,
    },
}

/// 控制端多久报告一次画面收得怎么样（[`ControllerDatagram::Report`]）
pub const REPORT_EVERY: Duration = Duration::from_millis(500);

/// 一段时间里画面收得怎么样（[`ControllerDatagram::Report`]）。都是这段时间里的个数，不是累计的
#[derive(Encode, Decode, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VideoReport {
    /// 从帧流上收完的帧
    #[n(0)]
    pub frames: u32,
    /// 其中等重传卡住过的：读到一半停住了一阵（丢了包，QUIC 只按顺序交出数据），后面的帧却先到了
    #[n(1)]
    pub stalled: u32,
}

impl VideoReport {
    /// 什么都没收到
    pub fn is_empty(&self) -> bool {
        self.frames == 0
    }
}

/// 被控端 → 控制端的控制数据报（见模块说明的"走哪条通道"）。变体的编号不能改、不能复用
#[derive(Encode, Decode, Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostDatagram {
    /// 回应 [`ControllerDatagram::Ping`]，用于测量端到端往返时延。
    #[n(0)]
    Pong {
        #[n(0)]
        t: u64,
    },
    /// 量一条路（中转、直连）的往返时延：直连通着时被控端定时在两条路上各发一个（`t` 是被控端的时钟，微秒），
    /// 控制端从收到它的那条路回 [`ControllerDatagram::Echo`]。画面、声音走哪条路据此决定（见 crate 说明的"直连"）
    #[n(1)]
    Probe {
        #[n(0)]
        t: u64,
    },
    /// 被控端物理光标位置（仅当控制端在 [`crate::handshake::ControllerIntro::cursor_pos`] 声明支持时发送）。
    /// `x`/`y` 为第 `display` 块显示器内的归一化坐标（`0..=65535`）；`inside = false` 表示光标已离开该显示器。
    #[n(2)]
    CursorPos {
        #[n(0)]
        display: u8,
        #[n(1)]
        x: u16,
        #[n(2)]
        y: u16,
        #[n(3)]
        inside: bool,
    },
}

/// 单张按需抓图编码数据的最大字节数（留足 CBOR 头与 AEAD 标签余量，严格小于 `MAX_BULK_MSG = 2 MiB`）
pub const MAX_SCREENSHOT_BYTES: usize = 1_500_000;

open_enum! {
    /// 按需静态抓图的编码格式（开放枚举：未来新增格式在旧端安全解码为 `Unknown` 并回退为 JPEG）
    #[derive(Default)]
    pub enum ImageFormat {
        #[default]
        Jpeg = 0 => "jpeg",
        Png = 1 => "png",
    }
}

impl ImageFormat {
    pub fn or_jpeg(self) -> Self {
        if self.is_known() {
            self
        } else {
            ImageFormat::Jpeg
        }
    }
}

/// 物理显示器像素坐标系下的矩形区域
#[derive(Encode, Decode, Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CropRect {
    #[n(0)]
    pub x: u32,
    #[n(1)]
    pub y: u32,
    #[n(2)]
    pub width: u32,
    #[n(3)]
    pub height: u32,
}

#[derive(Encode, Decode, Debug, Clone, PartialEq, Eq)]
pub struct ScreenshotRequest {
    #[n(0)]
    pub req_id: u32,
    #[n(1)]
    pub display: Option<u8>,
    #[n(2)]
    pub crop: Option<CropRect>,
    #[n(3)]
    pub max_long: u16,
    #[n(4)]
    pub format: ImageFormat,
    #[n(5)]
    pub quality: u8,
    #[n(6)]
    pub draw_cursor: bool,
    /// `true` 时与本会话基线帧比对像素变化，仅回传脏区域裁剪图（无变化时返回空字节与 `changed=Some(false)`）。
    #[cbor(n(7), default, skip_if = "is_false")]
    pub diff_only: bool,
    /// `> 0` 时在温热采集槽上最多等待这么多毫秒直到画面发生变化再短暂稳定后抓图（上限 5000ms）。
    #[cbor(n(8), default, skip_if = "is_zero_u16")]
    pub wait_change_ms: u16,
    /// 抓图模式标志：`0` = 常规抓图；`1` = 仅记录本会话动作前基线帧（不编码图片）；`2` = 仅等待画面变化而不消耗基线帧。
    #[cbor(n(9), default, skip_if = "is_zero")]
    pub baseline_only: u8,
}

#[derive(Encode, Decode, Debug, Clone, PartialEq, Eq)]
pub struct ScreenshotReply {
    #[n(0)]
    pub req_id: u32,
    #[n(1)]
    pub display: u8,
    #[n(2)]
    pub display_width: u32,
    #[n(3)]
    pub display_height: u32,
    #[n(4)]
    pub crop: CropRect,
    #[n(5)]
    pub image_width: u32,
    #[n(6)]
    pub image_height: u32,
    #[n(7)]
    pub mime: String,
    #[cbor(n(8), with = "minicbor::bytes")]
    pub data: Vec<u8>,
    #[n(9)]
    pub error: Option<String>,
    /// 当请求启用增量比对或等待变化时指示画面是否确实发生变化（`Some(false)` 表示无变化且无图）。
    #[cbor(n(10), default, skip_if = "Option::is_none")]
    pub changed: Option<bool>,
    /// 变化像素占比（0..=100），超过 65% 时自动回落全屏。
    #[cbor(n(11), default, skip_if = "Option::is_none")]
    pub diff_ratio_pct: Option<u8>,
}

/// 单次透明标注请求允许的条目上限与自动消退上限
pub const MAX_ANNOTATIONS: usize = 16;
pub const MAX_ANNOTATION_TTL_MS: u32 = 30_000;
/// 原生 UI 语义树单次抓取的节点与深度上限
pub const MAX_UI_NODES: u16 = 200;
pub const MAX_UI_DEPTH: u8 = 12;

open_enum! {
    /// 被控端本地物理人类接管/急停原因
    pub enum McpInterruptReason {
        HumanMouse = 0 => "humanMouse",
        HumanKey = 1 => "humanKey",
        DoubleEsc = 2 => "doubleEsc",
    }
}

open_enum! {
    /// 透明屏幕标注图元种类
    pub enum AnnotationKind {
        Circle = 0 => "circle",
        Rect = 1 => "rect",
        Arrow = 2 => "arrow",
        Text = 3 => "text",
        Badge = 4 => "badge",
    }
}

#[derive(Encode, Decode, Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AnnotationItem {
    #[n(0)]
    pub kind: AnnotationKind,
    /// 归一化起点 X（[0.0, 1.0]，相对于目标显示器左上角）
    #[n(1)]
    pub x: f32,
    /// 归一化起点 Y（[0.0, 1.0]）
    #[n(2)]
    pub y: f32,
    /// `Rect`/`Circle` 为归一化宽/半径，`Arrow` 为终点 X
    #[n(3)]
    pub x2: f32,
    /// `Rect`/`Circle` 为归一化高/半径，`Arrow` 为终点 Y
    #[n(4)]
    pub y2: f32,
    #[n(5)]
    pub label: Option<String>,
    #[n(6)]
    pub color: Option<String>,
}

#[derive(Encode, Decode, Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AnnotationRequest {
    #[n(0)]
    pub req_id: u32,
    #[n(1)]
    pub display: u8,
    #[n(2)]
    pub clear: bool,
    #[n(3)]
    pub ttl_ms: u32,
    #[n(4)]
    pub items: Vec<AnnotationItem>,
}

#[derive(Encode, Decode, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UiTreeRequest {
    #[n(0)]
    pub req_id: u32,
    #[n(1)]
    pub hwnd: Option<u64>,
    #[n(2)]
    pub max_nodes: u16,
    #[n(3)]
    pub max_depth: u8,
    #[n(4)]
    pub interactive_only: bool,
    #[n(5)]
    pub query: Option<String>,
}

#[derive(Encode, Decode, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UiNode {
    #[n(0)]
    pub id: u32,
    #[n(1)]
    pub parent_id: Option<u32>,
    #[n(2)]
    pub role: String,
    #[n(3)]
    pub name: String,
    #[n(4)]
    pub value: Option<String>,
    #[n(5)]
    pub x: i32,
    #[n(6)]
    pub y: i32,
    #[n(7)]
    pub width: u32,
    #[n(8)]
    pub height: u32,
    #[n(9)]
    pub enabled: bool,
    #[n(10)]
    pub focused: bool,
    #[n(11)]
    pub selected: bool,
}

#[derive(Encode, Decode, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UiTreeReply {
    #[n(0)]
    pub req_id: u32,
    #[n(1)]
    pub window_title: String,
    #[n(2)]
    pub process_name: String,
    #[n(3)]
    pub window_hwnd: u64,
    #[n(4)]
    pub display: u8,
    #[n(5)]
    pub display_width: u32,
    #[n(6)]
    pub display_height: u32,
    #[n(7)]
    pub nodes: Vec<UiNode>,
    #[n(8)]
    pub truncated: bool,
    #[n(9)]
    pub error: Option<String>,
}

#[derive(Encode, Decode, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SystemStatusReply {
    #[n(0)]
    pub req_id: u32,
    #[n(1)]
    pub locked: bool,
    #[n(2)]
    pub uac_prompt: bool,
    #[n(3)]
    pub user_logged_in: bool,
    #[n(4)]
    pub desktop_name: String,
    #[n(5)]
    pub caps_lock: bool,
    #[n(6)]
    pub sas_required: bool,
    #[n(7)]
    pub tray_ready: bool,
    /// 本机物理键鼠空闲毫秒数（排除远端注入与唤醒脉冲；`< 0.3.9` 旧版被控端省略该字段时解码为 0，需结合 `McpReady.version >= 2` 判读）
    #[cbor(n(8), default)]
    #[serde(default)]
    pub local_idle_ms: u64,
    /// 当前连在本机上的非 MCP 人类远控会话数
    #[cbor(n(9), default)]
    #[serde(default)]
    pub human_controllers: u16,
    /// 非 MCP 人类远控会话距离最近一次键鼠输入的毫秒数（无人类远控输入时为 `u64::MAX`）
    #[cbor(n(10), default)]
    #[serde(default)]
    pub remote_human_idle_ms: u64,
    /// 锁屏显示与控制台拓扑是否处于唤醒或热插拔重配稳定窗口中（旧版被控端省略时解码为 `false`）
    #[cbor(n(11), default)]
    #[serde(default)]
    pub display_settling: bool,
}

#[derive(Encode, Decode, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WindowEntry {
    #[n(0)]
    pub hwnd: u64,
    #[n(1)]
    pub pid: u32,
    #[n(2)]
    pub process_name: String,
    #[n(3)]
    pub class_name: String,
    #[n(4)]
    pub title: String,
    #[n(5)]
    pub visible: bool,
    #[n(6)]
    pub minimized: bool,
    #[n(7)]
    pub focused: bool,
    #[n(8)]
    pub x: i32,
    #[n(9)]
    pub y: i32,
    #[n(10)]
    pub width: i32,
    #[n(11)]
    pub height: i32,
}

/// 剪贴板同步的文本上限
pub const MAX_CLIPBOARD_TEXT: usize = 1 << 20;

/// 输入在路上（控制端的队列、网络）耗了这么久就过时了：控制端不再发，被控端收到了也不执行
/// （见模块说明的"过时的输入"）
pub const INPUT_MAX_AGE: Duration = Duration::from_secs(2);

/// 画质设置（由控制端 UI 选择，被控端会做范围校验）。JSON（界面传来的）是 camelCase
#[derive(Encode, Decode, Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct QualitySettings {
    /// 最大帧率 1..=120
    #[n(0)]
    pub fps: u8,
    /// 目标码率 kbps
    #[n(1)]
    pub bitrate_kbps: u32,
    /// 输出画面短边上限（如 720/1080），0 表示不限制
    #[n(2)]
    pub max_short: u16,
    /// 根据网络状况自动下调/恢复码率
    #[n(3)]
    pub adaptive: bool,
    /// 期望的编码格式（被控端不支持时自动回退到 H.264；不认识的格式也是 H.264，见 [`QualitySettings::sanitized`]）
    #[n(4)]
    pub codec: Codec,
    /// 把被控端的光标画进画面里（控制端的游戏模式，见模块说明的"鼠标"）：光标显示着、在这一路的显示器上时画上去，
    /// 光标单独移动（画面没变）也出新的一帧。隐藏了就不画；已经是画面里的软件光标（[`CursorVisibility::InFrame`]）
    /// 也不再画一遍。不画（默认）不写进线上的数组
    #[cbor(n(5), default, skip_if = "is_false")]
    #[serde(default)]
    pub draw_cursor: bool,
    /// 是否请求 4:4:4 全色度（真彩）编码（仅 HEVC 硬件支持时生效，不支持自动回退 4:2:0）
    #[cbor(n(6), default, skip_if = "is_false")]
    #[serde(default, skip_serializing_if = "is_false")]
    pub chroma_444: bool,
    /// 只暂停本会话的视频，保留选屏和其它通道；恢复时从关键帧开始。旧被控端忽略尾项，
    /// 所以暂停时仍带上后台的帧率和码率。和光标一样是临时状态，不存入设备画质。
    #[cbor(n(7), default, skip_if = "is_false")]
    #[serde(default, skip_serializing_if = "is_false")]
    pub video_paused: bool,
}

/// 默认是 false 的开关在数组末尾时省略
pub(crate) fn is_false(v: &bool) -> bool {
    !*v
}

impl Default for QualitySettings {
    fn default() -> Self {
        Self {
            fps: 30,
            bitrate_kbps: 4_000,
            max_short: 1080,
            adaptive: true,
            codec: Codec::H264,
            draw_cursor: false,
            chroma_444: false,
            video_paused: false,
        }
    }
}

/// 直连模式允许的最高码率上限（500 Mbps）。
pub const MAX_BITRATE_KBPS: u32 = 500_000;
/// 经中转服务器转发时的硬熔断码率上限（35 Mbps），防止直连回退中转时瞬间打爆中转带宽。
pub const MAX_RELAY_BITRATE_KBPS: u32 = 35_000;

impl QualitySettings {
    /// 范围校验；不认识的编码格式按 H.264、传输方式按自动处理
    pub fn sanitized(mut self) -> Self {
        self.fps = self.fps.clamp(1, 144);
        self.bitrate_kbps = self.bitrate_kbps.clamp(100, MAX_BITRATE_KBPS);
        self.codec = self.codec.or_h264();
        self
    }
}

open_enum! {
    pub enum MouseButton {
        Left = 0 => "left",
        Right = 1 => "right",
        Middle = 2 => "middle",
        Back = 3 => "back",
        Forward = 4 => "forward",
    }
}

open_enum! {
    /// 触摸点的阶段
    pub enum TouchPhase {
        Down = 0 => "down",
        Move = 1 => "move",
        Up = 2 => "up",
        /// 手势被打断（例如控制端的系统接管了触摸）：被控端松开这个触摸点
        Cancel = 3 => "cancel",
    }
}

open_enum! {
    /// Apple Pencil / 压感笔事件阶段（仅在 iPad 无线扩展副屏且被控端声明 [`HostHello::stylus`] 时使用）
    pub enum StylusPhase {
        Hover = 0 => "hover",
        Down = 1 => "down",
        Move = 2 => "move",
        Up = 3 => "up",
        Cancel = 4 => "cancel",
    }
}

/// 同时按下的触摸点上限（与 Android 手势的上限一致）
pub const MAX_TOUCH_POINTS: u8 = 10;

/// 输入事件。
///
/// 里面的枚举值（按钮、触摸阶段、系统操作）是开放的：对方版本新增的值是 `Unknown`，被控端不执行这个事件。
/// 对方版本新增的事件整个跳过（[`ControllerMsg::Input`] 的 `events` 是 [`crate::cbor::open_vec`]）。
///
/// 界面传给控制端服务的 JSON：`{"type":"mouseMove","x":0.5,"y":0.5}`、`{"type":"releaseAll"}`（和其它界面 JSON 一样是 camelCase）
#[derive(Encode, Decode, Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum InputEvent {
    /// 移到这个位置：归一化坐标（0..=1），相对第 `stream` 路画面（见模块说明的"多屏"）；
    /// 远程应用多窗口会话可选携带稳定 `window_id` 防止子窗口槽位压缩后错路由。
    #[n(0)]
    MouseMove {
        #[n(0)]
        x: f32,
        #[n(1)]
        y: f32,
        #[cbor(n(2), skip_if = "is_zero")]
        #[serde(default, skip_serializing_if = "is_zero")]
        stream: u8,
        #[cbor(n(3), default, skip_if = "Option::is_none")]
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window_id: Option<u32>,
    },
    /// 相对移动（被控端光标隐藏时，见模块说明）。单位是鼠标的原始计数，约等于被控端的一个像素；
    /// 被控端按真实鼠标的移动注入（游戏读到的就是这个移动量），不换算成坐标
    #[n(1)]
    MouseDelta {
        #[n(0)]
        dx: i32,
        #[n(1)]
        dy: i32,
    },
    #[n(2)]
    MouseButton {
        #[n(0)]
        button: MouseButton,
        #[n(1)]
        down: bool,
    },
    /// 滚轮，120 = 一格
    #[n(3)]
    Wheel {
        #[n(0)]
        dx: i16,
        #[n(1)]
        dy: i16,
    },
    /// 物理按键，取值为 W3C `KeyboardEvent.code`（如 `KeyA`、`ControlLeft`）
    #[n(4)]
    Key {
        #[n(0)]
        code: String,
        #[n(1)]
        down: bool,
    },
    /// 直接输入一段 Unicode 文本
    #[n(5)]
    Text {
        #[n(0)]
        text: String,
    },
    /// 释放所有按下的键（控制端失焦时发送，防止按键粘连）
    #[n(6)]
    ReleaseAll,
    /// 触摸点（只发给 [`HostHello::touch`] 的被控端）。`id` 区分同时按下的手指（小于 [`MAX_TOUCH_POINTS`]），
    /// 坐标同 `MouseMove`。同一批里的触摸事件是同一时刻的
    #[n(7)]
    Touch {
        #[n(0)]
        id: u8,
        #[n(1)]
        phase: TouchPhase,
        #[n(2)]
        x: f32,
        #[n(3)]
        y: f32,
    },
    /// 系统操作（只发被控端在 [`HostHello::actions`] 里列出的）
    #[n(8)]
    System {
        #[n(0)]
        action: SystemAction,
    },
    /// 第 `pad` 个手柄（小于 [`MAX_GAMEPADS`]）现在的样子，同 XInput 的 `XINPUT_GAMEPAD`（见模块说明的"手柄"）：
    /// 按钮是 [`gamepad_buttons`] 的位，扳机 0-255，摇杆 -32768..=32767、Y 轴向上为正。
    /// 只发给说了能接手柄（[`HostMsg::Gamepad`]）的被控端。界面的 JSON 里是 0 的可以不写
    #[n(9)]
    Gamepad {
        #[n(0)]
        pad: u8,
        #[n(1)]
        #[serde(default)]
        buttons: u16,
        #[n(2)]
        #[serde(default)]
        left_trigger: u8,
        #[n(3)]
        #[serde(default)]
        right_trigger: u8,
        #[n(4)]
        #[serde(default)]
        left_x: i16,
        #[n(5)]
        #[serde(default)]
        left_y: i16,
        #[n(6)]
        #[serde(default)]
        right_x: i16,
        #[n(7)]
        #[serde(default)]
        right_y: i16,
    },
    /// 第 `pad` 个手柄拔掉了：被控端拔掉对应的虚拟手柄
    #[n(10)]
    GamepadRemoved {
        #[n(0)]
        pad: u8,
    },
    /// 压感笔输入（Apple Pencil / Stylus）：仅当被控端声明 [`HostHello::stylus`] 时发送。
    /// 归一化坐标 `x, y`（0..=1）相对第 `stream` 路画面，`pressure` 为 0..=1，`tilt_x/y` 为 -90..=90 度，`twist` 为 0..=359 度。
    #[n(11)]
    Stylus {
        #[n(0)]
        x: f32,
        #[n(1)]
        y: f32,
        #[n(2)]
        #[serde(default)]
        pressure: f32,
        #[n(3)]
        #[serde(default)]
        tilt_x: i8,
        #[n(4)]
        #[serde(default)]
        tilt_y: i8,
        #[n(5)]
        #[serde(default)]
        twist: u16,
        #[n(6)]
        phase: StylusPhase,
        #[n(7)]
        #[serde(default)]
        eraser: bool,
        #[n(8)]
        #[serde(default)]
        pointer_id: u32,
        #[cbor(n(9), skip_if = "is_zero")]
        #[serde(default, skip_serializing_if = "is_zero")]
        stream: u8,
    },
}

impl InputEvent {
    /// 把一批输入里相邻的鼠标移动合并：绝对移动只留最后一个，相对移动相加；同一个手柄相邻的、按钮没变的状态
    /// 只留最后一个（见模块说明的"手柄"）；同一支压感笔相邻的 `Hover` 或 `Move`（同 `pointer_id`/`stream`/`eraser`）
    /// 只留最后一个，绝不跨越 `Down`/`Up`/`Cancel`。按键、点击、按钮的先后顺序不变（移动不会越过点击）
    pub fn coalesce(events: &mut Vec<InputEvent>) {
        let mut out: Vec<InputEvent> = Vec::with_capacity(events.len());
        for e in events.drain(..) {
            match (out.last_mut(), e) {
                (
                    Some(InputEvent::MouseMove {
                        x,
                        y,
                        stream,
                        window_id,
                    }),
                    InputEvent::MouseMove {
                        x: nx,
                        y: ny,
                        stream: ns,
                        window_id: nw,
                    },
                ) => {
                    (*x, *y, *stream, *window_id) = (nx, ny, ns, nw);
                }
                (
                    Some(InputEvent::MouseDelta { dx, dy }),
                    InputEvent::MouseDelta { dx: ndx, dy: ndy },
                ) => {
                    *dx = dx.saturating_add(ndx);
                    *dy = dy.saturating_add(ndy);
                }
                (Some(last), e) if last.same_gamepad_buttons(&e) => *last = e,
                (Some(last), e) if last.coalescable_stylus(&e) => *last = e,
                (_, e) => out.push(e),
            }
        }
        *events = out;
    }

    /// 事件里的枚举值都认识（对方版本新增的按钮、触摸阶段、系统操作不认识），手柄的序号在范围里。
    /// 不认识的事件被控端不执行
    pub fn understood(&self) -> bool {
        match self {
            InputEvent::MouseButton { button, .. } => button.is_known(),
            InputEvent::Touch { phase, .. } => phase.is_known(),
            InputEvent::System { action } => action.is_known(),
            InputEvent::Gamepad { pad, .. } | InputEvent::GamepadRemoved { pad } => {
                *pad < MAX_GAMEPADS
            }
            InputEvent::Stylus {
                phase,
                x,
                y,
                pressure,
                ..
            } => phase.is_known() && x.is_finite() && y.is_finite() && pressure.is_finite(),
            _ => true,
        }
    }

    /// 同一支压感笔相邻且阶段同为 `Hover`（且 `eraser`/`pointer_id`/`stream` 一致）：后一个取代前一个；
    /// `StylusPhase::Move` 落笔轨迹采样点绝不合并，确保 240Hz Apple Pencil 曲线平滑无折线。
    fn coalescable_stylus(&self, next: &InputEvent) -> bool {
        matches!(
            (self, next),
            (
                InputEvent::Stylus {
                    phase: StylusPhase::Hover,
                    eraser: e1,
                    pointer_id: id1,
                    stream: s1,
                    ..
                },
                InputEvent::Stylus {
                    phase: StylusPhase::Hover,
                    eraser: e2,
                    pointer_id: id2,
                    stream: s2,
                    ..
                },
            ) if e1 == e2 && id1 == id2 && s1 == s2
        )
    }

    /// 同一个手柄、按钮一样的两个状态（只有摇杆、扳机不一样）：后一个可以取代前一个
    pub fn same_gamepad_buttons(&self, next: &InputEvent) -> bool {
        matches!(
            (self, next),
            (
                InputEvent::Gamepad { pad, buttons, .. },
                InputEvent::Gamepad { pad: p, buttons: b, .. },
            ) if pad == p && buttons == b
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesce_keeps_order_and_sums_deltas() {
        let mv = |x, y, stream| InputEvent::MouseMove {
            x,
            y,
            stream,
            window_id: None,
        };
        let mut v = vec![
            mv(0.1, 0.1, 0),
            // 移到另一路画面上：只留最后一个，连同它在哪一路
            mv(0.2, 0.3, 1),
            InputEvent::MouseButton {
                button: MouseButton::Right,
                down: true,
            },
            InputEvent::MouseDelta { dx: 3, dy: -1 },
            InputEvent::MouseDelta { dx: 4, dy: -2 },
            InputEvent::MouseButton {
                button: MouseButton::Right,
                down: false,
            },
            InputEvent::MouseDelta { dx: 1, dy: 1 },
        ];
        InputEvent::coalesce(&mut v);
        assert_eq!(
            v,
            [
                mv(0.2, 0.3, 1),
                InputEvent::MouseButton {
                    button: MouseButton::Right,
                    down: true
                },
                InputEvent::MouseDelta { dx: 7, dy: -3 },
                InputEvent::MouseButton {
                    button: MouseButton::Right,
                    down: false
                },
                InputEvent::MouseDelta { dx: 1, dy: 1 },
            ]
        );
    }

    #[test]
    fn coalesce_merges_stylus_hover_only_and_preserves_move_stroke_samples() {
        let pen = |x: f32, phase: StylusPhase| InputEvent::Stylus {
            x,
            y: 0.5,
            pressure: if phase == StylusPhase::Hover { 0.0 } else { 0.7 },
            tilt_x: 0,
            tilt_y: 0,
            twist: 0,
            phase,
            eraser: false,
            pointer_id: 1,
            stream: 0,
        };
        let mut v = vec![
            pen(0.1, StylusPhase::Hover),
            pen(0.2, StylusPhase::Hover),
            pen(0.2, StylusPhase::Down),
            pen(0.3, StylusPhase::Move),
            pen(0.4, StylusPhase::Move),
            pen(0.5, StylusPhase::Move),
            pen(0.6, StylusPhase::Up),
        ];
        InputEvent::coalesce(&mut v);
        assert_eq!(
            v,
            vec![
                pen(0.2, StylusPhase::Hover),
                pen(0.2, StylusPhase::Down),
                pen(0.3, StylusPhase::Move),
                pen(0.4, StylusPhase::Move),
                pen(0.5, StylusPhase::Move),
                pen(0.6, StylusPhase::Up),
            ]
        );
    }

    /// 手柄：同一个手柄只有摇杆、扳机变了的相邻状态只留最后一个；按钮变了、换了手柄的不合并；序号超出范围的不执行
    #[test]
    fn gamepads() {
        let pad = |pad, buttons, left_x| InputEvent::Gamepad {
            pad,
            buttons,
            left_trigger: 0,
            right_trigger: 0,
            left_x,
            left_y: 0,
            right_x: 0,
            right_y: 0,
        };
        let mut v = vec![
            pad(0, 0, 1),
            pad(0, 0, 2),
            pad(0, gamepad_buttons::A, 3),
            pad(0, gamepad_buttons::A, 4),
            pad(1, gamepad_buttons::A, 5),
            pad(0, 0, 6),
            InputEvent::GamepadRemoved { pad: 1 },
            pad(0, 0, 7),
        ];
        InputEvent::coalesce(&mut v);
        assert_eq!(
            v,
            [
                pad(0, 0, 2),
                pad(0, gamepad_buttons::A, 4),
                pad(1, gamepad_buttons::A, 5),
                pad(0, 0, 6),
                InputEvent::GamepadRemoved { pad: 1 },
                pad(0, 0, 7),
            ]
        );
        assert!(pad(MAX_GAMEPADS - 1, 0, 0).understood());
        assert!(!pad(MAX_GAMEPADS, 0, 0).understood());
        assert!(!InputEvent::GamepadRemoved { pad: MAX_GAMEPADS }.understood());

        // CBOR：同一个状态进出一样；状态、震动走控制通道
        let full = InputEvent::Gamepad {
            pad: 3,
            buttons: 0xF7FF,
            left_trigger: 255,
            right_trigger: 1,
            left_x: i16::MIN,
            left_y: i16::MAX,
            right_x: -2,
            right_y: 3,
        };
        let back: InputEvent = minicbor::decode(&minicbor::to_vec(&full).unwrap()).unwrap();
        assert_eq!(back, full);
        let state = HostMsg::Gamepad {
            state: GamepadSupport::Unknown(9),
            detail: None,
        };
        let back: HostMsg = minicbor::decode(&minicbor::to_vec(&state).unwrap()).unwrap();
        assert!(matches!(
            back,
            HostMsg::Gamepad {
                state: GamepadSupport::Unknown(9),
                detail: None
            }
        ));
        let rumble = HostMsg::Rumble {
            pad: 1,
            large: 200,
            small: 0,
        };
        let back: HostMsg = minicbor::decode(&minicbor::to_vec(&rumble).unwrap()).unwrap();
        assert!(matches!(
            back,
            HostMsg::Rumble {
                pad: 1,
                large: 200,
                small: 0
            }
        ));
        for m in [state, rumble] {
            assert_eq!(m.lane(), SessionLane::Control);
        }

        // 界面的 JSON：是 0 的可以不写
        assert_eq!(
            serde_json::from_value::<InputEvent>(
                serde_json::json!({ "type": "gamepad", "pad": 1, "buttons": 4096, "leftX": -5 })
            )
            .unwrap(),
            InputEvent::Gamepad {
                pad: 1,
                buttons: gamepad_buttons::A,
                left_trigger: 0,
                right_trigger: 0,
                left_x: -5,
                left_y: 0,
                right_x: 0,
                right_y: 0,
            }
        );
        assert_eq!(
            serde_json::to_value(InputEvent::GamepadRemoved { pad: 2 }).unwrap(),
            serde_json::json!({ "type": "gamepadRemoved", "pad": 2 })
        );
        assert_eq!(
            serde_json::to_value([GamepadSupport::NoDriver, GamepadSupport::NoPermission]).unwrap(),
            serde_json::json!(["noDriver", "noPermission"])
        );
    }

    #[test]
    fn codec_codes_match_the_media_header() {
        for (c, id) in [(Codec::H264, 0), (Codec::H265, 1), (Codec::AV1, 2)] {
            assert_eq!(c.code(), id);
            assert_eq!(Codec::from_code(id), c);
            // CBOR 里的编号和媒体包头里的一样
            assert_eq!(minicbor::to_vec(c).unwrap(), [id as u8]);
        }
        assert_eq!(Codec::from_code(3), Codec::Unknown(3));
        assert_eq!(Codec::KNOWN, [Codec::H264, Codec::H265, Codec::AV1]);
    }

    /// 对方版本新增的编码格式、结束原因：认识的照用，不认识的留着原值，由收的一方决定怎么办
    #[test]
    fn new_enum_values_from_a_newer_peer() {
        let wire = |codec: u8| {
            let mut e = minicbor::Encoder::new(Vec::new());
            e.array(5).unwrap();
            e.u8(60).unwrap().u32(8000).unwrap().u16(1080).unwrap();
            e.bool(true).unwrap().u8(codec).unwrap();
            e.into_writer()
        };
        let q: QualitySettings = minicbor::decode(&wire(9)).unwrap();
        assert_eq!((q.fps, q.codec), (60, Codec::Unknown(9)));
        assert_eq!(q.sanitized().codec, Codec::H264);
        let q: QualitySettings = minicbor::decode(&wire(2)).unwrap();
        assert_eq!(q.codec, Codec::AV1);
        assert!(!q.draw_cursor);
        assert!(!q.video_paused);

        let report = VideoReport {
            frames: 60,
            stalled: 2,
        };
        for stream in [0, 3] {
            let r = ControllerDatagram::Report { report, stream };
            let back: ControllerDatagram = minicbor::decode(&minicbor::to_vec(r).unwrap()).unwrap();
            assert_eq!(back, r);
        }
        assert!(VideoReport::default().is_empty());

        // Bye(77)：[9, [77]]
        let mut e = minicbor::Encoder::new(Vec::new());
        e.array(2).unwrap().u32(9).unwrap();
        e.array(1).unwrap().u32(77).unwrap();
        let bye = e.into_writer();
        let m: HostMsg = minicbor::decode(&bye).unwrap();
        assert!(matches!(m, HostMsg::Bye(ByeReason::Unknown(77))));

        // 新的平台、编码格式、系统操作：留在列表里，其它字段照常
        let hello = HostHello {
            hostname: "PC".into(),
            os: "OS".into(),
            version: "1".into(),
            displays: vec![],
            current_display: 0,
            codecs: vec![Codec::Unknown(7), Codec::H265],
            platform: Platform::Unknown(9),
            touch: true,
            actions: vec![SystemAction::Unknown(40), SystemAction::Home],
            shown: vec![0],
            streams: 9,
            mac: Some("AA:BB:CC:DD:EE:FF".into()),
            chroma_444: true,
            stylus: true,
            cursor_pos: true,
        };
        let back: HostHello = minicbor::decode(&minicbor::to_vec(&hello).unwrap()).unwrap();
        assert_eq!(back.codecs, hello.codecs);
        assert_eq!(back.platform.or_linux(), Platform::Linux);
        assert_eq!(back.actions, hello.actions);
        assert!(back.touch);
        assert_eq!(back.shown, [0]);
        assert_eq!(back.mac.as_deref(), Some("AA:BB:CC:DD:EE:FF"));
        // 最多几路不超过本端的上限；不说（0）就是只能看一个
        assert_eq!(back.max_streams(), crate::MAX_STREAMS);
        let one = HostHello {
            streams: 0,
            mac: None,
            ..back
        };
        assert_eq!(one.max_streams(), 1);
        let one_back: HostHello = minicbor::decode(&minicbor::to_vec(&one).unwrap()).unwrap();
        assert_eq!(one_back.mac, None);
        // 旧版本没有第 11 个字段（mac）时向后兼容，解码为 None
        let mut old_enc = minicbor::Encoder::new(Vec::new());
        old_enc
            .array(11)
            .unwrap()
            .str("PC")
            .unwrap()
            .str("OS")
            .unwrap()
            .str("1")
            .unwrap()
            .array(0)
            .unwrap()
            .u8(0)
            .unwrap()
            .array(0)
            .unwrap()
            .u8(0)
            .unwrap()
            .bool(false)
            .unwrap()
            .array(0)
            .unwrap()
            .array(1)
            .unwrap()
            .u8(0)
            .unwrap()
            .u8(1)
            .unwrap();
        let legacy: HostHello = minicbor::decode(&old_enc.into_writer()).unwrap();
        assert_eq!(legacy.hostname, "PC");
        assert_eq!(legacy.streams, 1);
        assert_eq!(legacy.mac, None);

        // 多屏：第 0 路的字段不写（和只有一路时的字节一样），别的路写上
        let ack = |stream| ControllerDatagram::Ack {
            seq: 5,
            arrived: 6,
            stream,
        };
        assert_eq!(minicbor::to_vec(ack(0)).unwrap(), [0x82, 1, 0x82, 5, 6]);
        for m in [
            ack(2),
            ControllerDatagram::Lost {
                decoded: 3,
                stream: 1,
            },
        ] {
            let back: ControllerDatagram = minicbor::decode(&minicbor::to_vec(m).unwrap()).unwrap();
            assert_eq!(back, m);
        }
        let view = ControllerMsg::View {
            streams: vec![
                StreamView::display(1),
                StreamView {
                    display: 0,
                    max_short: 720,
                },
            ],
        };
        let back: ControllerMsg = minicbor::decode(&minicbor::to_vec(&view).unwrap()).unwrap();
        assert!(
            matches!(back, ControllerMsg::View { ref streams } if streams.len() == 2 && streams[1].max_short == 720)
        );
        assert_eq!(view.lane(), SessionLane::Control);
        assert_eq!(stricter_short(0, 720), 720);
        assert_eq!(stricter_short(1080, 0), 1080);
        assert_eq!(stricter_short(1080, 720), 720);

        // 麦克风的状态：新版本加的状态留着原值（控制端当作接不了），没有说明的不带 detail
        let mic = HostMsg::Mic {
            state: MicState::Unknown(9),
            detail: None,
            driver_state: None,
            can_install_driver: false,
        };
        let back: HostMsg = minicbor::decode(&minicbor::to_vec(&mic).unwrap()).unwrap();
        assert!(matches!(
            back,
            HostMsg::Mic {
                state: MicState::Unknown(9),
                detail: None,
                driver_state: None,
                can_install_driver: false,
            }
        ));
        assert_eq!(back.lane(), SessionLane::Control);
        assert_eq!(
            ControllerMsg::Mic { enabled: true }.lane(),
            SessionLane::Control
        );
        assert_eq!(ControllerMsg::SetupMicDriver.lane(), SessionLane::Control);

        // 隐私屏的状态：新版本加的状态留着原值，控制端当作不支持
        let privacy = HostMsg::Privacy {
            state: PrivacyState::Unknown(9),
            detail: None,
        };
        let back: HostMsg = minicbor::decode(&minicbor::to_vec(&privacy).unwrap()).unwrap();
        assert!(matches!(
            back,
            HostMsg::Privacy {
                state: PrivacyState::Unknown(9),
                detail: None
            }
        ));
        assert_eq!(back.lane(), SessionLane::Control);
        assert_eq!(
            ControllerMsg::Privacy { enabled: true }.lane(),
            SessionLane::Control
        );
        let exit = HostMsg::Notice(Some(Notice::PrivacyLocalExit));
        let back: HostMsg = minicbor::decode(&minicbor::to_vec(&exit).unwrap()).unwrap();
        assert!(matches!(
            back,
            HostMsg::Notice(Some(Notice::PrivacyLocalExit))
        ));

        // 按钮不认识的输入事件：解得出来，被控端不执行
        let e = InputEvent::MouseButton {
            button: MouseButton::Unknown(12),
            down: true,
        };
        let back: InputEvent = minicbor::decode(&minicbor::to_vec(&e).unwrap()).unwrap();
        assert_eq!(back, e);
        assert!(!back.understood());
        assert!(InputEvent::ReleaseAll.understood());
    }

    /// 界面的 JSON 都是 camelCase（和 `airhand_link::controller` 的命令、事件一样）
    #[test]
    fn json_is_camel_case() {
        use serde_json::json;
        let q = QualitySettings {
            fps: 60,
            bitrate_kbps: 8000,
            max_short: 1080,
            adaptive: true,
            codec: Codec::AV1,
            draw_cursor: true,
            chroma_444: false,
            video_paused: true,
        };
        assert_eq!(
            serde_json::to_value(q).unwrap(),
            json!({ "fps": 60, "bitrateKbps": 8000, "maxShort": 1080, "adaptive": true, "codec": "av1", "drawCursor": true, "videoPaused": true })
        );
        // 省略光标设置时使用默认值
        let old: QualitySettings = serde_json::from_value(
            json!({ "fps": 60, "bitrateKbps": 8000, "maxShort": 1080, "adaptive": true, "codec": "av1" }),
        )
        .unwrap();
        assert!(!old.draw_cursor);
        assert!(!old.video_paused);
        let events = vec![
            InputEvent::MouseMove {
                x: 0.5,
                y: 0.25,
                stream: 0,
                window_id: None,
            },
            InputEvent::MouseMove {
                x: 0.0,
                y: 1.0,
                stream: 2,
                window_id: None,
            },
            InputEvent::MouseButton {
                button: MouseButton::Left,
                down: true,
            },
            InputEvent::Touch {
                id: 1,
                phase: TouchPhase::Cancel,
                x: 0.0,
                y: 1.0,
            },
            InputEvent::System {
                action: SystemAction::QuickSettings,
            },
            InputEvent::ReleaseAll,
        ];
        let v = serde_json::to_value(&events).unwrap();
        assert_eq!(
            v,
            json!([
                { "type": "mouseMove", "x": 0.5, "y": 0.25 },
                { "type": "mouseMove", "x": 0.0, "y": 1.0, "stream": 2 },
                { "type": "mouseButton", "button": "left", "down": true },
                { "type": "touch", "id": 1, "phase": "cancel", "x": 0.0, "y": 1.0 },
                { "type": "system", "action": "quickSettings" },
                { "type": "releaseAll" }
            ])
        );
        assert_eq!(
            serde_json::from_value::<Vec<InputEvent>>(v).unwrap(),
            events
        );
        assert_eq!(
            serde_json::to_value(Platform::Android).unwrap(),
            json!("android")
        );
        assert_eq!(
            serde_json::to_value([MicState::NoDevice, MicState::Ready]).unwrap(),
            json!(["noDevice", "ready"])
        );
        assert_eq!(
            serde_json::to_value([
                PrivacyState::Unsupported,
                PrivacyState::Off,
                PrivacyState::On,
                PrivacyState::Failed,
            ])
            .unwrap(),
            json!(["unsupported", "off", "on", "failed"])
        );
        assert_eq!(
            serde_json::to_value(StreamView {
                display: 1,
                max_short: 720
            })
            .unwrap(),
            json!({ "display": 1, "maxShort": 720 })
        );
        assert_eq!(
            serde_json::from_value::<StreamView>(json!({ "display": 2 })).unwrap(),
            StreamView::display(2)
        );
    }

    #[test]
    fn mcp_messages_roundtrip_and_pack_screenshot_bytes_compactly() {
        let payload = vec![0xffu8; MAX_SCREENSHOT_BYTES];
        let reply = HostMsg::Screenshot(ScreenshotReply {
            req_id: 42,
            display: 0,
            display_width: 3840,
            display_height: 2160,
            crop: CropRect {
                x: 0,
                y: 0,
                width: 3840,
                height: 2160,
            },
            image_width: 1568,
            image_height: 882,
            mime: "image/jpeg".into(),
            data: payload,
            error: None,
            changed: None,
            diff_ratio_pct: None,
        });
        assert_eq!(reply.lane(), SessionLane::Bulk);
        let encoded = crate::framing::encode(&reply);
        assert!(
            encoded.len() < crate::MAX_BULK_MSG - crate::handshake::SEAL_OVERHEAD,
            "encoded screenshot ({}) must fit inside MAX_BULK_MSG",
            encoded.len()
        );
        let crate::framing::Decoded::Msg(HostMsg::Screenshot(got)) =
            crate::framing::decode(&encoded[crate::framing::PREFIX..]).unwrap()
        else {
            panic!("failed to decode ScreenshotReply");
        };
        assert_eq!(got.req_id, 42);
        assert_eq!(got.data.len(), MAX_SCREENSHOT_BYTES);

        let req = ControllerMsg::CaptureScreenshot(ScreenshotRequest {
            req_id: 7,
            display: Some(1),
            crop: None,
            max_long: 1568,
            format: ImageFormat::Unknown(99),
            quality: 85,
            draw_cursor: false,
            diff_only: false,
            wait_change_ms: 0,
            baseline_only: 0,
        });
        assert_eq!(req.lane(), SessionLane::Control);
        let encoded_req = crate::framing::encode(&req);
        let crate::framing::Decoded::Msg(ControllerMsg::CaptureScreenshot(got_req)) =
            crate::framing::decode(&encoded_req[crate::framing::PREFIX..]).unwrap()
        else {
            panic!("failed to decode ScreenshotRequest");
        };
        assert_eq!(got_req.format, ImageFormat::Unknown(99));
        assert_eq!(got_req.format.or_jpeg(), ImageFormat::Jpeg);
    }
}
