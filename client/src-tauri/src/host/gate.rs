//! 被控端的端到端身份和授权（协议见 `airhand_proto::handshake`）：本机的身份密钥、配对码、配对过的控制端。
//!
//! * 都保存在 config.toml 里（`[host]`、`[[paired]]`，见 [`crate::config`]），身份密钥和配对码加密保存；
//! * 配对的规则（没配对过的都要配对码、连错几次暂停、换码之后旧握手作废）和 Android 共用，在
//!   [`airhand_link::host::pairing`]；这里只管保存到哪里、托盘里显示什么；
//! * 更换控制码时配对码也换一个、配对过的控制端全部忘掉（见 [`DesktopGate::reset`]）。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use airhand_link::host::{Admitted, Gate, Pairing, PairingState, PairingStore};
use airhand_link::secure::{Identity, PairingAttempt, hex};
use airhand_proto::handshake::PublicKey;
use tracing::{info, warn};

use crate::config;
use crate::status::StatusHub;

#[derive(Debug, Clone)]
struct SessionMeta {
    is_mcp: bool,
    read_only: bool,
    last_input_at: Option<Instant>,
}

pub struct DesktopGate {
    identity: Identity,
    pairing: Pairing,
    hub: StatusHub,
    sessions: Mutex<HashMap<u64, SessionMeta>>,
}

/// 配对状态写进 config.toml，托盘里显示配对码、暂停了没有、配对过几个
struct ConfigStore(StatusHub);

impl PairingStore for ConfigStore {
    fn changed(&self, state: &PairingState) {
        if let Err(e) = config::save_pairing_state(state) {
            warn!("can't save the pairing state: {e:#}");
        }
        publish(&self.0, state);
    }
}

fn publish(hub: &StatusHub, state: &PairingState) {
    let pairing = Some(state.code.clone());
    let (locked, paired) = (state.locked, state.paired.len());
    hub.send_if_modified(|s| {
        let changed =
            s.host.pairing != pairing || s.host.pairing_locked != locked || s.host.paired != paired;
        s.host.pairing = pairing;
        s.host.pairing_locked = locked;
        s.host.paired = paired;
        changed
    });
}

impl DesktopGate {
    /// 读出 config.toml 里的身份、配对码、配对过的控制端；没有的生成并保存（写不进去的只在这次运行里有效）
    pub fn load(hub: StatusHub) -> Arc<Self> {
        let saved = config::host_security();
        let identity = match saved.key {
            Some(k) => Identity::from_private(k),
            None => {
                let id = Identity::generate();
                if let Err(e) = config::save_host_key(id.private()) {
                    warn!(
                        "can't save this computer's identity ({e:#}); controllers will see a new one after a restart"
                    );
                }
                info!(key = %hex(id.public()), "created this computer's end-to-end identity");
                id
            }
        };
        let pairing = Pairing::new(Some(saved.pairing), ConfigStore(hub.clone()));
        let state = pairing.state();
        let pub_hex = hex(identity.public());
        info!(key = %pub_hex, paired = state.paired.len(), "host identity loaded");
        hub.send_modify(|s| {
            s.host.host_key = Some(pub_hex.clone());
        });
        publish(&hub, &state);
        Arc::new(Self {
            identity,
            pairing,
            hub,
            sessions: Mutex::new(HashMap::new()),
        })
    }

    /// 本机用户换一个配对码（托盘菜单）：暂停的配对也随之恢复。配对过的控制端不受影响
    pub fn new_pairing_code(&self) {
        self.pairing.new_code();
    }

    /// 忘掉所有配对过的控制端（托盘菜单）：它们下次要重新输入配对码
    pub fn forget_paired(&self) {
        self.pairing.forget();
    }

    /// 更换控制码：配对码也换一个，配对过的控制端全部忘掉
    pub fn reset(&self) {
        self.pairing.reset();
    }

    pub(crate) fn is_mcp_name(name: &str) -> bool {
        name == "MCP" || name.ends_with(" (MCP)")
    }

    /// 握手刚通过时预登记会话元信息，消除 `confirmed()` 与首条 `QuerySystemStatus` 之间的竞态。
    pub fn register_early(&self, session_id: u64, name: &str) {
        let is_mcp = Self::is_mcp_name(name);
        self.sessions
            .lock()
            .unwrap()
            .entry(session_id)
            .or_insert(SessionMeta {
                is_mcp,
                read_only: false,
                last_input_at: None,
            });
    }

    /// 会话已经通过认证并开始：只显示加密握手中确认过的名称。服务器的 Incoming 不发布到列表。
    pub fn admitted(&self, session_id: u64, ip: std::net::IpAddr, a: &Admitted) {
        let is_mcp = Self::is_mcp_name(&a.name);
        {
            let mut map = self.sessions.lock().unwrap();
            let entry = map.entry(session_id).or_insert(SessionMeta {
                is_mcp,
                read_only: false,
                last_input_at: None,
            });
            if is_mcp {
                entry.is_mcp = true;
            }
        }
        self.hub.send_modify(|s| {
            s.host.controllers.push(crate::status::Controller {
                session_id,
                peer: airhand_proto::signal::Peer {
                    name: a.name.clone(),
                    ip,
                },
                safety: Some(a.safety.clone()),
                application: a.mode == airhand_proto::handshake::SessionMode::Application,
            });
        });
    }

    /// 更新某会话的 MCP 身份与只读锁标记。
    pub fn set_mcp_session(&self, session_id: u64, read_only: bool) {
        let mut map = self.sessions.lock().unwrap();
        let entry = map.entry(session_id).or_insert(SessionMeta {
            is_mcp: true,
            read_only,
            last_input_at: None,
        });
        entry.is_mcp = true;
        entry.read_only = read_only;
    }

    /// 记录非 MCP 人类远控会话的一次真实键鼠输入时刻。
    pub fn record_remote_input(&self, session_id: u64) {
        if let Some(entry) = self.sessions.lock().unwrap().get_mut(&session_id)
            && !entry.is_mcp
        {
            entry.last_input_at = Some(Instant::now());
        }
    }

    /// 会话结束时移除活跃元信息。
    pub fn session_ended(&self, session_id: u64) {
        self.sessions.lock().unwrap().remove(&session_id);
    }

    /// Public X25519 key of this host (used to derive privacy-preserving LAN mDNS tags).
    pub fn public_key(&self) -> [u8; 32] {
        *self.identity.public()
    }

    /// 清空全部中转会话元信息（中转掉线时保留活跃的局域网免中转直连会话）。
    pub fn clear_relay_sessions(&self) {
        self.sessions
            .lock()
            .unwrap()
            .retain(|&sid, _| airhand_link::lan::is_lan_session(sid));
    }

    /// 统计除 `exclude_session_id` 以外的非 MCP 人类远控会话数，以及最近一次远端人类输入距今毫秒数。
    pub fn co_control_snapshot(&self, exclude_session_id: u64) -> (u16, u64) {
        let now = Instant::now();
        let map = self.sessions.lock().unwrap();
        let mut human_count = 0usize;
        let mut min_idle_ms = u64::MAX;
        for (&sid, meta) in map.iter() {
            if sid == exclude_session_id || meta.is_mcp {
                continue;
            }
            human_count += 1;
            if let Some(t) = meta.last_input_at {
                let idle = now.saturating_duration_since(t).as_millis() as u64;
                min_idle_ms = min_idle_ms.min(idle);
            }
        }
        (human_count.min(u16::MAX as usize) as u16, min_idle_ms)
    }
}

impl Gate for DesktopGate {
    fn identity(&self) -> Identity {
        self.identity.clone()
    }

    fn begin_pairing(&self) -> Option<Box<dyn PairingAttempt + '_>> {
        self.pairing.begin()
    }

    fn is_known(&self, key: &PublicKey) -> bool {
        self.pairing.is_known(key)
    }

    #[cfg(any(windows, target_os = "macos"))]
    fn application(&self) -> bool {
        super::capture::window::supported()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use airhand_link::host::pairing::MAX_FAILURES;

    /// 名额被占满时，真的握手也被拒绝，控制端不会出现在托盘的列表里；名额放掉之后暂停配对，托盘里看得到
    #[tokio::test]
    async fn reserved_pairing_budget_rejects_a_real_handshake_without_publishing_a_controller() {
        use airhand_link::secure::{
            InitiatorParams, ResponderParams, controller_intro, initiate, respond,
        };
        let hub = crate::status::new_hub();
        let gate = DesktopGate::load(hub.clone());
        let reserved: Vec<_> = (0..MAX_FAILURES)
            .map(|_| gate.begin_pairing().unwrap())
            .collect();
        let code = reserved[0].code().to_string();
        assert_eq!(hub.borrow().host.pairing.as_deref(), Some(code.as_str()));
        let me = Identity::generate();
        let intro = controller_intro("unverified", "test", Default::default(), false, Vec::new());
        let (a, b) = tokio::io::duplex(65536);
        let (mut ar, mut aw) = tokio::io::split(a);
        let (br, mut bw) = tokio::io::split(b);
        let (initiator, init) = initiate(InitiatorParams {
            code: 123456,
            me: &me,
            host_key: None,
            pairing: Some(&code),
            intro: &intro,
        })
        .unwrap();
        let (controller, host) = tokio::join!(
            initiator.finish(&mut ar, &mut aw),
            respond(
                &init,
                &mut bw,
                async { Ok(br) },
                ResponderParams {
                    code: 123456,
                    gate: &*gate
                }
            ),
        );
        let error = controller
            .err()
            .expect("a sixth concurrent attempt must be refused");
        assert_eq!(
            error.downcast_ref::<airhand_link::Problem>(),
            Some(&airhand_link::Problem::PairingUnavailable)
        );
        assert!(host.is_err());
        assert!(hub.borrow().host.controllers.is_empty());
        drop(reserved);
        assert!(hub.borrow().host.pairing_locked);
        gate.new_pairing_code();
        assert!(!hub.borrow().host.pairing_locked);
        assert_ne!(hub.borrow().host.pairing.as_deref(), Some(code.as_str()));
    }

    /// 托盘里的配对过几个跟着变；更换控制码时全部忘掉
    #[test]
    fn the_tray_follows_the_pairing_state() {
        let hub = crate::status::new_hub();
        let gate = DesktopGate::load(hub.clone());
        let key = *Identity::generate().public();
        assert!(gate.begin_pairing().unwrap().complete(key, "PC"));
        assert!(gate.is_known(&key));
        assert_eq!(hub.borrow().host.paired, 1);
        gate.reset();
        assert!(!gate.is_known(&key));
        assert_eq!(hub.borrow().host.paired, 0);
    }

    #[test]
    fn co_control_snapshot_separates_mcp_and_human_controllers() {
        let hub = crate::status::new_hub();
        let gate = DesktopGate::load(hub);

        // Session 10: MCP session (auto-tagged via "(MCP)" suffix)
        gate.register_early(10, "mac-wujie (MCP)");
        assert_eq!(gate.co_control_snapshot(10), (0, u64::MAX));
        assert_eq!(gate.co_control_snapshot(99), (0, u64::MAX));

        // Session 20: Human GUI console session
        gate.register_early(20, "mac-xiling");
        assert_eq!(gate.co_control_snapshot(10), (1, u64::MAX));
        // Human GUI session sees 0 *other* human controllers
        assert_eq!(gate.co_control_snapshot(20), (0, u64::MAX));

        // Record human input on session 20, and ensure MCP input on 10 never pollutes idle
        gate.record_remote_input(10);
        assert_eq!(gate.co_control_snapshot(20), (0, u64::MAX));
        gate.record_remote_input(20);
        let (humans, idle_ms) = gate.co_control_snapshot(10);
        assert_eq!(humans, 1);
        assert!(idle_ms < 500);

        // Switching session 20 to MCP via SetMcpSession removes it from human_controllers
        gate.set_mcp_session(20, true);
        assert_eq!(gate.co_control_snapshot(10), (0, u64::MAX));

        gate.session_ended(10);
        gate.session_ended(20);
    }
}
