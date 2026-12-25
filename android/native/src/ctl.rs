//! 控制端：在 [`airhand_link::controller::ControllerService`] 外面包一层给 Kotlin 用的接口。
//!
//! * 服务事件（与服务器的连接状态、等待的被控端上线了）：JSON 字符串，[`Ctl::poll_event`] 取：
//!   `{"type":"server","state":ServerState}`、`{"type":"hostOnline","code":123456}`、`devicePresence` 快照（和网页控制台一样）；
//! * 会话数据：每个会话一个队列，[`Ctl::poll_session`] 取。画面 / 光标 / 声音是媒体包
//!   （`airhand_proto::media`，第一个字节是类型 1 / 2 / 3），会话事件是 JSON（第一个字节是 `{`）；
//! * 命令：JSON（[`Cmd`]：`connect` 加上和桌面版、网页版一样的 [`Command`]），[`Ctl::call`] 执行。
//!   画面的确认走单独的 [`Ctl::ack`]（每帧一次，不经过 JSON）。
//!
//! 和网页控制台一样用 [`Frontend::Browser`]：画面在 Kotlin 那边确认；默认送进解码器后确认，
//! 音画同步时进入有界等待队列后确认，避免主动等待被当成网络拥塞。剪贴板也由 Kotlin 自己处理。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use airhand_link::controller::{Command, ConnectOptions, ControllerService, Frontend, HostOnline};
use airhand_link::net::{MemoryTrust, Report, TrustStore, format_fingerprint, parse_fingerprint};
use airhand_link::secure::{Identity, hex, unhex32};
use airhand_link::{LinkConfig, Problem, ServerState};
use airhand_proto::signal::WatchedDevice;
use anyhow::Result;
use serde::Deserialize;
use serde_json::json;

use crate::queue::Queue;
use crate::rt::rt;
use crate::session_queue::SessionQueue;

/// 连接服务器用的配置（Kotlin 传来的 JSON）
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkSettings {
    pub server: String,
    /// 设置里填的证书指纹；空字符串表示第一次连上时记下（见 `airhand_link::net`）
    #[serde(default)]
    pub fingerprint: String,
    /// 之前第一次连上服务器时记下的指纹（Kotlin 保存在设置里，见 [`TRUST_EVENT`]）
    #[serde(default)]
    pub trust: Option<Learned>,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub os: String,
    /// 本机的端到端加密身份：64 位十六进制的私钥（Kotlin 保存在应用的私有目录里）。
    /// 没有时生成一个，用 [`IDENTITY_EVENT`] 交给 Kotlin 保存。做被控端和做控制端用的是同一个
    #[serde(default)]
    pub identity: Option<String>,
}

/// 本机还没有身份、刚生成了一个：`{"type":"identity","key":"64 位十六进制的私钥"}`，
/// Kotlin 保存下来，下次启动时放在 [`LinkSettings::identity`] 里传回来
pub const IDENTITY_EVENT: &str = "identity";

/// 第一次连上服务器时记下的指纹
#[derive(Debug, Deserialize)]
pub struct Learned {
    pub server: String,
    pub fp: String,
}

/// 第一次连上服务器时发给 Kotlin 的事件：`{"type":"serverTrust","server":"...","fp":"64 位十六进制"}`，
/// Kotlin 保存下来，下次启动时放在 [`LinkSettings::trust`] 里传回来
pub const TRUST_EVENT: &str = "serverTrust";

/// 记下的指纹先放在内存里，同时交给 Kotlin 保存
struct EventTrust {
    mem: MemoryTrust,
    events: Arc<Queue<String>>,
}

impl TrustStore for EventTrust {
    fn load(&self, server: &str) -> Option<[u8; 32]> {
        self.mem.load(server)
    }

    fn save(&self, server: &str, fp: [u8; 32]) {
        self.mem.save(server, fp);
        self.events.push(
            json!({ "type": TRUST_EVENT, "server": server, "fp": format_fingerprint(&fp) })
                .to_string(),
        );
    }
}

impl LinkSettings {
    /// 本机的身份（见 [`LinkSettings::identity`]）。没有就生成一个，把它作为事件（[`IDENTITY_EVENT`]）放进 `events`
    pub fn identity(&self, events: &Queue<String>) -> Identity {
        if let Some(k) = self.identity.as_deref().and_then(unhex32) {
            return Identity::from_private(k);
        }
        let id = Identity::generate();
        events.push(json!({ "type": IDENTITY_EVENT, "key": hex(id.private()) }).to_string());
        id
    }

    /// `events`：第一次连上服务器时把记下的指纹作为事件（[`TRUST_EVENT`]）放进这里
    pub fn link(&self, events: Arc<Queue<String>>) -> Result<LinkConfig> {
        let learned = self.trust.as_ref().and_then(|t| {
            let fp = parse_fingerprint(&t.fp).ok()??;
            Some((t.server.trim(), fp))
        });
        let mem = match learned {
            Some((server, fp)) => MemoryTrust::with(server, Some(fp)),
            None => MemoryTrust::default(),
        };
        Ok(LinkConfig::new(
            self.server.trim(),
            &self.fingerprint,
            self.name.clone(),
            self.os.clone(),
        )?
        .with_store(Arc::new(EventTrust { mem, events })))
    }
}

/// Kotlin 发来的命令
#[derive(Debug, Deserialize)]
#[serde(tag = "cmd", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum Cmd {
    /// 只替换列表，不等网络；快照由 `poll_event` 取。
    WatchDevices {
        generation: u32,
        devices: Vec<WatchedDevice>,
    },
    /// 连接被控端（阻塞到有结果），回复 `SessionInfo`。`code` 加上 [`ConnectOptions`] 的字段：重连凭证、
    /// 记下的对方公钥、配对码、开始时的画质和声音（和桌面版、网页版一样）
    Connect {
        code: String,
        #[serde(flatten)]
        opts: ConnectOptions,
    },
    /// 被控端复制的文件（会话事件 `clipboardFiles` 的 `clip`）：回复给 Kotlin 用的 `key`（见 crate::files）
    RemoteFiles { sid: u32, clip: u32 },
    /// 手机上分享给 Airhand 的文件（打开着的文件描述符）：公告给被控端，它粘贴时才来取（见 crate::files）
    OfferFiles {
        sid: u32,
        files: Vec<crate::files::FdFile>,
    },
    /// 跨网代发 Wake-on-LAN（经中转服务器转发给在线且已认证的其他被控端）
    WakeRelay {
        mac: String,
        #[serde(default)]
        relays: Vec<airhand_proto::signal::WolRelayPeer>,
    },
    /// 对会话的操作
    #[serde(untagged)]
    Session(Command),
}

pub struct Ctl {
    svc: ControllerService,
    events: Arc<Queue<String>>,
    sessions: Mutex<HashMap<u32, Arc<SessionQueue>>>,
}

impl Ctl {
    pub fn start(cfg: &LinkSettings) -> Result<Arc<Ctl>> {
        let events = Arc::new(Queue::new(256));
        let link = Arc::new(cfg.link(events.clone())?);
        let ev = events.clone();
        let report: Report = Arc::new(move |s: ServerState| {
            ev.push(json!({ "type": "server", "state": s }).to_string());
        });
        let ev = events.clone();
        let host_online: HostOnline = Arc::new(move |code: u32| {
            ev.push(json!({ "type": "hostOnline", "code": code }).to_string());
        });
        let identity = cfg.identity(&events);
        let svc =
            ControllerService::start(link, rt().handle().clone(), report, host_online, identity);
        Ok(Arc::new(Ctl {
            svc,
            events,
            sessions: Mutex::default(),
        }))
    }

    pub fn poll_event(&self, timeout: Duration) -> Option<String> {
        self.events.pop(timeout)
    }

    pub fn poll_session(&self, sid: u32, timeout: Duration) -> Option<Vec<u8>> {
        let q = self.sessions.lock().unwrap().get(&sid).cloned()?;
        q.pop(timeout)
    }

    /// 界面收到了这一帧。Android 只看一个显示器：都是第 0 路画面
    pub fn ack(&self, sid: u32, seq: u32) {
        let _ = self.svc.ack(sid, 0, seq);
    }

    /// 界面采集、编码好的一个麦克风声音包（`airhand_proto::media` 的声音包：头 + Opus）。
    /// 先用 `mic` 命令打开；没打开、包不对、网络跟不上时丢掉
    pub fn mic(&self, sid: u32, packet: &[u8]) {
        let _ = self.svc.mic(sid, bytes::Bytes::copy_from_slice(packet));
    }

    /// 执行命令，返回 JSON：`{"ok": ...}` 或 `{"err": Problem}`
    pub fn call(&self, json: &str) -> String {
        let cmd: Cmd = match serde_json::from_str(json) {
            Ok(c) => c,
            Err(e) => return err(Problem::failed(format!("bad command: {e}"))),
        };
        let r = match cmd {
            Cmd::WatchDevices {
                generation,
                devices,
            } => {
                let events = self.events.clone();
                self.svc
                    .watch_devices(generation, devices, move |snapshot| {
                        events.push(
                            json!({
                                "type": "devicePresence",
                                "generation": snapshot.generation,
                                "online": snapshot.online,
                                "offline": snapshot.offline,
                            })
                            .to_string(),
                        );
                    })
            }
            Cmd::Connect { code, opts } => return self.connect(&code, opts),
            Cmd::RemoteFiles { sid, clip } => {
                return match self.svc.remote_files(sid, clip) {
                    Ok(o) => json!({ "ok": crate::files::register(o) }).to_string(),
                    Err(p) => err(p),
                };
            }
            Cmd::OfferFiles { sid, files } => {
                let provider = crate::files::FdFiles::new(files);
                if provider.is_empty() {
                    Ok(())
                } else {
                    self.svc.offer_files(sid, Arc::new(provider))
                }
            }
            Cmd::WakeRelay { mac, relays } => {
                let Some(bytes) = airhand_proto::parse_mac(&mac) else {
                    return err(Problem::failed("invalid MAC address"));
                };
                return match rt().block_on(self.svc.wake_relay(bytes, relays)) {
                    Ok(forwarded) => json!({ "ok": { "forwarded": forwarded } }).to_string(),
                    Err(p) => err(p),
                };
            }
            Cmd::Session(c) => {
                if let Command::Disconnect { sid } = c
                    && let Some(q) = self.sessions.lock().unwrap().remove(&sid)
                {
                    q.close();
                }
                self.svc.command(c)
            }
        };
        match r {
            Ok(()) => json!({ "ok": null }).to_string(),
            Err(p) => err(p),
        }
    }

    fn connect(&self, code: &str, opts: ConnectOptions) -> String {
        let queue = Arc::new(SessionQueue::default());
        let result = rt().block_on(
            self.svc
                .connect(code, opts, queue.clone(), Frontend::Browser),
        );
        match result {
            Ok(info) => {
                self.sessions.lock().unwrap().insert(info.sid, queue);
                json!({ "ok": info }).to_string()
            }
            Err(p) => err(p),
        }
    }
}

impl Drop for Ctl {
    fn drop(&mut self) {
        self.events.close();
        for (_, q) in self.sessions.lock().unwrap().drain() {
            q.close();
        }
    }
}

fn err(p: Problem) -> String {
    json!({ "err": p }).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_parse() {
        // 和桌面版、网页版共用的命令样例（crates/airhand-link/tests/protocol.json）
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../crates/airhand-link/tests/protocol.json"
        ))
        .unwrap();
        for c in fixture["commands"].as_array().unwrap() {
            let parsed: Cmd =
                serde_json::from_value(c.clone()).unwrap_or_else(|e| panic!("{c}: {e}"));
            assert!(matches!(parsed, Cmd::Session(_)), "{c}");
        }

        // connect：`code` 加上共用的连接选项（同一个样例）
        let mut connect = fixture["connectOptions"].clone();
        connect["cmd"] = json!("connect");
        connect["code"] = json!("123 456");
        let Cmd::Connect { code, opts } = serde_json::from_value(connect).unwrap() else {
            panic!("not a connect");
        };
        assert_eq!(code, "123 456");
        assert_eq!(
            opts,
            serde_json::from_value::<ConnectOptions>(fixture["connectOptions"].clone()).unwrap()
        );
        assert!(opts.audio && opts.resume.is_some_and(|r| r[15] == 16));
        // 第一次连：只有控制码
        let c: Cmd = serde_json::from_str(r#"{"cmd":"connect","code":"123456"}"#).unwrap();
        assert!(matches!(c, Cmd::Connect { opts, .. } if opts == ConnectOptions::default()));
        // 隐私屏与断开后锁屏命令直通给 airhand_link::controller::Command
        let p: Cmd = serde_json::from_str(r#"{"cmd":"privacy","sid":3,"enabled":true}"#).unwrap();
        assert!(matches!(
            p,
            Cmd::Session(Command::Privacy {
                sid: 3,
                enabled: true
            })
        ));
        let l: Cmd =
            serde_json::from_str(r#"{"cmd":"lockOnDisconnect","sid":3,"enabled":true}"#).unwrap();
        assert!(matches!(
            l,
            Cmd::Session(Command::LockOnDisconnect {
                sid: 3,
                enabled: true
            })
        ));
        let hm: Cmd =
            serde_json::from_str(r#"{"cmd":"hostMute","sid":3,"enabled":true}"#).unwrap();
        assert!(matches!(
            hm,
            Cmd::Session(Command::HostMute {
                sid: 3,
                enabled: true
            })
        ));
    }

    #[test]
    fn watching_devices_requires_full_tokens() {
        let mut cmd = json!({
            "cmd": "watchDevices",
            "generation": 9,
            "devices": [{"code": 123456, "resume": vec![7; 16]}],
        });
        assert!(
            matches!(serde_json::from_value::<Cmd>(cmd.clone()).unwrap(),
            Cmd::WatchDevices { generation: 9, devices }
            if devices == [WatchedDevice { code: 123456, resume: [7; 16] }])
        );
        cmd["devices"][0]["resume"] = json!(null);
        assert!(serde_json::from_value::<Cmd>(cmd).is_err());
    }

    #[test]
    fn bad_config_is_an_error() {
        let cfg = LinkSettings {
            server: "127.0.0.1:4433".into(),
            fingerprint: "zz".into(),
            trust: None,
            name: String::new(),
            os: String::new(),
            identity: None,
        };
        assert!(cfg.link(Arc::new(Queue::new(4))).is_err());
    }

    /// 第一次连上时记下的指纹：Kotlin 传回来的按服务器地址认，新记下的作为事件交给 Kotlin
    #[test]
    fn learned_fingerprint_roundtrip() {
        let cfg: LinkSettings = serde_json::from_str(&format!(
            r#"{{"server":" relay:4433 ","fingerprint":"","trust":{{"server":"relay:4433","fp":"{}"}}}}"#,
            "ab".repeat(32)
        ))
        .unwrap();
        let events = Arc::new(Queue::new(4));
        let link = cfg.link(events.clone()).unwrap();
        assert!(!link.pinned());
        let airhand_link::net::Trust::FirstUse(store) = &link.trust else {
            panic!("expected trust on first use");
        };
        assert_eq!(store.load("relay:4433"), Some([0xab; 32]));
        assert_eq!(store.load("other:4433"), None);
        store.save("other:4433", [1; 32]);
        let e: serde_json::Value =
            serde_json::from_str(&events.pop(Duration::ZERO).unwrap()).unwrap();
        assert_eq!(
            e,
            json!({ "type": "serverTrust", "server": "other:4433", "fp": "01".repeat(32) })
        );
        // 没有 trust 字段（之前的版本存的设置）也能用
        let old: LinkSettings =
            serde_json::from_str(r#"{"server":"relay:4433","fingerprint":""}"#).unwrap();
        assert!(old.trust.is_none());
    }

    #[test]
    fn invalid_code() {
        let ctl = Ctl::start(&LinkSettings {
            server: "127.0.0.1:1".into(),
            fingerprint: String::new(),
            trust: None,
            name: "test".into(),
            os: "test".into(),
            identity: Some("11".repeat(32)),
        })
        .unwrap();
        let r: serde_json::Value = serde_json::from_str(&ctl.call(
            r#"{"cmd":"connect","code":"12","resume":null,"settings":{"fps":30,"bitrateKbps":4000,"maxShort":1080,"adaptive":true,"codec":"h264"},"audio":false}"#,
        ))
        .unwrap();
        assert_eq!(r, json!({ "err": { "kind": "invalidCode" } }));
        // 没有这个会话
        let r: serde_json::Value =
            serde_json::from_str(&ctl.call(r#"{"cmd":"keyframe","sid":9}"#)).unwrap();
        assert_eq!(r, json!({ "err": { "kind": "noSession" } }));
        // 第一个事件是"正在连接服务器"
        let e: serde_json::Value =
            serde_json::from_str(&ctl.poll_event(Duration::from_secs(5)).unwrap()).unwrap();
        assert_eq!(
            e,
            json!({ "type": "server", "state": { "state": "connecting" } })
        );
    }
}
