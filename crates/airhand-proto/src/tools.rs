//! Airhand `0.4.0` 进阶生产力工具与副屏扩展协议消息：
//!
//! * **按需虚拟显示器**（[`VirtualDisplayReq`] / [`VirtualDisplayReply`]）：供跨机借屏 1:1 分辨率匹配与 iPad Web 扩展副屏使用；
//! * **免亮屏交互式加密终端**（[`TermCtrlMsg`] / [`TermHostMsg`]）：原生 PTY（`openpty` / `ConPTY`）多路终端流；
//! * **端到端加密本地端口映射**（[`TunnelCtrlMsg`] / [`TunnelHostMsg`]）：基于 `512 KiB` 滑动窗口的 TCP 端口转发；
//! * **独立双栏远程文件管理器**（[`FsCtrlMsg`] / [`FsHostMsg`]）：免剪贴板、免亮屏的目录浏览与分块传输。
//!
//! 所有子协议枚举在 `HostMsg` / `ControllerMsg` 外层均包裹 `crate::cbor::opt`，确保旧端与未来新增子变体双向兼容，
//! 且全部复用既有 `SessionLane::Control` 与 `SessionLane::Bulk` 通道，现网中转服无需任何改动。

use minicbor::{Decode, Encode};
use serde::{Deserialize, Serialize};

use crate::SessionLane;
use crate::cbor::open_enum;

/// 终端单帧最大字节数（64 KiB）
pub const MAX_TERM_CHUNK: usize = 64 * 1024;
/// 小于等于此长度的终端输入走高优先级控制通道，保证敲键零队头延迟；长粘贴走大块通道
pub const TERM_FAST_INPUT_MAX: usize = 4 * 1024;
/// 单个会话最多同时打开的终端标签数
pub const MAX_TERMS_PER_SESSION: usize = 4;

/// 端口映射单帧数据上限（64 KiB）
pub const TUNNEL_CHUNK: usize = 64 * 1024;
/// 每条转发 TCP 连接的初始与最大接收窗口（512 KiB），防止慢连接占满大块通道或内存
pub const TUNNEL_WINDOW: u32 = 512 * 1024;
/// 单个会话同时活跃的端口映射 TCP 连接上限
pub const MAX_TUNNEL_CONNS: usize = 64;

/// 独立文件管理器单次读写分块上限（256 KiB，远低于 `MAX_BULK_MSG = 2 MiB`）
pub const FS_CHUNK: usize = 256 * 1024;
/// 单次目录列举返回的最大条目数
pub const FS_MAX_DIR_ITEMS: usize = 5_000;

// ───────────────────────────── 按需虚拟显示器 ─────────────────────────────

open_enum! {
    /// 被控端按需虚拟显示器的状态。不认识的值控制端当作不支持
    pub enum VirtualDisplayState {
        /// 当前平台或环境不支持创建虚拟显示器（如 Android、未装虚拟屏驱动的 Windows）
        Unsupported = 0 => "unsupported",
        /// 支持创建，当前未挂载虚拟显示器
        Off = 1 => "off",
        /// 当前已挂载虚拟显示器
        Active = 2 => "active",
        /// 创建或切换失败，`detail` 说明原因
        Failed = 3 => "failed",
    }
}

/// 控制端请求开启、调整或关闭被控端的虚拟扩展副屏
#[derive(Encode, Decode, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct VirtualDisplayReq {
    #[n(0)]
    pub enabled: bool,
    /// 期望的逻辑像素宽度（`hi_dpi = true` 时被控端底层同时挂载 `2x` 物理渲染分辨率）
    #[n(1)]
    pub width: u32,
    /// 期望的逻辑像素高度
    #[n(2)]
    pub height: u32,
    #[n(3)]
    pub hi_dpi: bool,
    #[n(4)]
    #[serde(default)]
    pub refresh_hz: u16,
    /// 会话断开或关闭虚拟屏时是否保留虚拟副屏在热待命池中（避免主屏重新插拔闪烁）
    #[cbor(n(5), default, skip_if = "Option::is_none")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_warm: Option<bool>,
    /// 虚拟扩展副屏相对于主屏的排列位置（如 `"bottom:0.50"` / `"left:0.35"`），为空时沿用被控端配置
    #[cbor(n(6), default, skip_if = "Option::is_none")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement: Option<String>,
}

/// 被控端虚拟扩展副屏的当前状态
#[derive(Encode, Decode, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct VirtualDisplayReply {
    #[n(0)]
    pub state: VirtualDisplayState,
    /// 虚拟显示器在 `HostMsg::Displays` 列表中的序号（激活且已被采集管线识别时给出）
    #[n(1)]
    pub display_index: Option<u8>,
    #[n(2)]
    pub width: u32,
    #[n(3)]
    pub height: u32,
    #[n(4)]
    pub hi_dpi: bool,
    #[n(5)]
    pub detail: Option<String>,
    /// 被控端虚拟显示器实际生效的刷新率（Hz，如请求 120Hz 回退 60Hz 时回报 `Some(60)`）
    #[cbor(n(6), default, skip_if = "Option::is_none")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_hz: Option<u16>,
}

// ───────────────────────────── 免亮屏加密终端 ─────────────────────────────

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Encode, Decode, Debug, Clone, PartialEq, Eq)]
pub enum TermCtrlMsg {
    #[n(0)]
    Open {
        #[n(0)]
        term_id: u32,
        #[n(1)]
        cols: u16,
        #[n(2)]
        rows: u16,
        #[n(3)]
        cwd: Option<String>,
        /// 指定要启动的 Shell（如 `"pwsh"` / `"powershell"` / `"cmd"` / `"zsh"` / `"bash"`，`None` 为自动选择）
        #[cbor(n(4), default, skip_if = "Option::is_none")]
        shell: Option<String>,
        /// 是否请求以管理员（Elevated Administrator）身份开启终端（默认 `false` 普通登录用户权限）
        #[cbor(n(5), default, skip_if = "is_false")]
        admin: bool,
    },
    #[n(1)]
    Input {
        #[n(0)]
        term_id: u32,
        #[cbor(n(1), with = "minicbor::bytes")]
        data: Vec<u8>,
    },
    #[n(2)]
    Resize {
        #[n(0)]
        term_id: u32,
        #[n(1)]
        cols: u16,
        #[n(2)]
        rows: u16,
    },
    #[n(3)]
    Close {
        #[n(0)]
        term_id: u32,
    },
}

impl TermCtrlMsg {
    pub fn lane(&self) -> SessionLane {
        match self {
            Self::Input { data, .. } if data.len() > TERM_FAST_INPUT_MAX => SessionLane::Bulk,
            Self::Open { .. } | Self::Input { .. } | Self::Resize { .. } | Self::Close { .. } => {
                SessionLane::Control
            }
        }
    }
}

#[derive(Encode, Decode, Debug, Clone, PartialEq, Eq)]
pub enum TermHostMsg {
    #[n(0)]
    Opened {
        #[n(0)]
        term_id: u32,
        #[n(1)]
        ok: bool,
        #[n(2)]
        shell: String,
        #[n(3)]
        detail: Option<String>,
        /// 当前已打开的终端实际是否处于管理员（High Mandatory / root）权限
        #[cbor(n(4), default, skip_if = "is_false")]
        admin: bool,
    },
    #[n(1)]
    Output {
        #[n(0)]
        term_id: u32,
        #[cbor(n(1), with = "minicbor::bytes")]
        data: Vec<u8>,
    },
    #[n(2)]
    Exited {
        #[n(0)]
        term_id: u32,
        #[n(1)]
        exit_code: Option<i32>,
    },
}

impl TermHostMsg {
    pub fn lane(&self) -> SessionLane {
        match self {
            // Exited 与 Output 走同一条有序大块流，防止直连控制流比中转大块流先到而截断末尾输出
            Self::Output { .. } | Self::Exited { .. } => SessionLane::Bulk,
            Self::Opened { .. } => SessionLane::Control,
        }
    }
}

// ───────────────────────────── 端到端加密端口映射 ─────────────────────────────

#[derive(Encode, Decode, Debug, Clone, PartialEq, Eq)]
pub enum TunnelCtrlMsg {
    #[n(0)]
    Open {
        #[n(0)]
        conn_id: u32,
        #[n(1)]
        target_host: String,
        #[n(2)]
        target_port: u16,
    },
    #[n(1)]
    Data {
        #[n(0)]
        conn_id: u32,
        #[cbor(n(1), with = "minicbor::bytes")]
        data: Vec<u8>,
    },
    #[n(2)]
    Credit {
        #[n(0)]
        conn_id: u32,
        #[n(1)]
        bytes: u32,
    },
    #[n(3)]
    Close {
        #[n(0)]
        conn_id: u32,
    },
    /// 发送方读到了本端 TCP `FIN`（半关闭写方向，反向数据照常收完）
    #[n(4)]
    Eof {
        #[n(0)]
        conn_id: u32,
    },
}

impl TunnelCtrlMsg {
    pub fn lane(&self) -> SessionLane {
        match self {
            // Data、Eof、Close 必须严格按序走同一条大块流：控制流在 P2P 直连上延迟更低，
            // 若 Eof/Close 走控制流会超越尚在中转大块流上的 Data，导致对端提前关闭 TCP 套接字
            Self::Data { .. } | Self::Eof { .. } | Self::Close { .. } => SessionLane::Bulk,
            Self::Open { .. } | Self::Credit { .. } => SessionLane::Control,
        }
    }
}

#[derive(Encode, Decode, Debug, Clone, PartialEq, Eq)]
pub enum TunnelHostMsg {
    #[n(0)]
    Opened {
        #[n(0)]
        conn_id: u32,
        #[n(1)]
        ok: bool,
        #[n(2)]
        detail: Option<String>,
    },
    #[n(1)]
    Data {
        #[n(0)]
        conn_id: u32,
        #[cbor(n(1), with = "minicbor::bytes")]
        data: Vec<u8>,
    },
    #[n(2)]
    Credit {
        #[n(0)]
        conn_id: u32,
        #[n(1)]
        bytes: u32,
    },
    #[n(3)]
    Close {
        #[n(0)]
        conn_id: u32,
        #[n(1)]
        detail: Option<String>,
    },
    #[n(4)]
    Eof {
        #[n(0)]
        conn_id: u32,
    },
}

impl TunnelHostMsg {
    pub fn lane(&self) -> SessionLane {
        match self {
            // 同 TunnelCtrlMsg：Data、Eof、Close 在同一条有序大块流上排队，保证半关闭与关闭绝不抢跑数据帧
            Self::Data { .. } | Self::Eof { .. } | Self::Close { .. } => SessionLane::Bulk,
            Self::Opened { .. } | Self::Credit { .. } => SessionLane::Control,
        }
    }
}

// ───────────────────────────── 独立双栏文件管理器 ─────────────────────────────

#[derive(Encode, Decode, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FsRoot {
    #[n(0)]
    pub name: String,
    #[n(1)]
    pub path: String,
    #[n(2)]
    pub kind: String,
}

#[derive(Encode, Decode, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FsItem {
    #[n(0)]
    pub name: String,
    #[n(1)]
    pub path: String,
    #[n(2)]
    pub is_dir: bool,
    #[n(3)]
    pub is_symlink: bool,
    #[n(4)]
    pub size: u64,
    #[n(5)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtime_ms: Option<u64>,
}

#[derive(Encode, Decode, Debug, Clone, PartialEq, Eq)]
pub enum FsCtrlMsg {
    #[n(0)]
    ListRoots {
        #[n(0)]
        req_id: u32,
    },
    #[n(1)]
    ListDir {
        #[n(0)]
        req_id: u32,
        #[n(1)]
        path: String,
    },
    #[n(2)]
    Mkdir {
        #[n(0)]
        req_id: u32,
        #[n(1)]
        path: String,
    },
    #[n(3)]
    Rename {
        #[n(0)]
        req_id: u32,
        #[n(1)]
        from: String,
        #[n(2)]
        to: String,
    },
    #[n(4)]
    Delete {
        #[n(0)]
        req_id: u32,
        #[n(1)]
        path: String,
    },
    #[n(5)]
    ReadChunk {
        #[n(0)]
        req_id: u32,
        #[n(1)]
        path: String,
        #[n(2)]
        offset: u64,
        #[n(3)]
        len: u32,
    },
    #[n(6)]
    WriteChunk {
        #[n(0)]
        req_id: u32,
        #[n(1)]
        path: String,
        #[n(2)]
        offset: u64,
        #[n(3)]
        truncate: bool,
        #[cbor(n(4), with = "minicbor::bytes")]
        data: Vec<u8>,
    },
}

impl FsCtrlMsg {
    pub fn lane(&self) -> SessionLane {
        match self {
            Self::WriteChunk { .. } => SessionLane::Bulk,
            Self::ListRoots { .. }
            | Self::ListDir { .. }
            | Self::Mkdir { .. }
            | Self::Rename { .. }
            | Self::Delete { .. }
            | Self::ReadChunk { .. } => SessionLane::Control,
        }
    }
}

#[derive(Encode, Decode, Debug, Clone, PartialEq, Eq)]
pub enum FsHostMsg {
    #[n(0)]
    Roots {
        #[n(0)]
        req_id: u32,
        #[n(1)]
        roots: Vec<FsRoot>,
        #[n(2)]
        home: String,
        #[n(3)]
        sep: String,
        #[n(4)]
        error: Option<String>,
    },
    #[n(1)]
    Dir {
        #[n(0)]
        req_id: u32,
        #[n(1)]
        path: String,
        #[n(2)]
        parent: Option<String>,
        #[n(3)]
        items: Vec<FsItem>,
        #[n(4)]
        error: Option<String>,
    },
    #[n(2)]
    OpResult {
        #[n(0)]
        req_id: u32,
        #[n(1)]
        ok: bool,
        #[n(2)]
        error: Option<String>,
    },
    #[n(3)]
    ReadResult {
        #[n(0)]
        req_id: u32,
        #[cbor(n(1), with = "minicbor::bytes")]
        data: Vec<u8>,
        #[n(2)]
        eof: bool,
        #[n(3)]
        total_size: u64,
        #[n(4)]
        error: Option<String>,
    },
}

impl FsHostMsg {
    pub fn lane(&self) -> SessionLane {
        match self {
            Self::Roots { .. } | Self::Dir { .. } | Self::ReadResult { .. } => SessionLane::Bulk,
            Self::OpResult { .. } => SessionLane::Control,
        }
    }
}
