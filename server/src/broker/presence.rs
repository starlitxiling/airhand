//! 设备列表订阅。只索引持有本服务器所签凭证的控制端；只有完整凭证匹配才报告状态。
//! 初始快照、替换订阅和状态变化都在 hosts 锁下完成，不会漏掉恰好同时发生的上下线。

use std::collections::HashMap;
use std::collections::hash_map::Entry;

use airhand_proto::signal::{DevicePresence, MAX_WATCHED_DEVICES, ResumeToken, WatchedDevice};
use anyhow::{Result, ensure};
use tokio::sync::watch;

use super::tokens::ct_eq;
use super::{Broker, SignalTx};

pub(super) struct Watcher {
    resume: ResumeToken,
    snapshot: watch::Sender<DevicePresence>,
}

/// 控制码 → 控制端连接 → 订阅。变化只通知订阅了这个控制码的连接。
pub(super) type Watchers = HashMap<u32, HashMap<u64, Watcher>>;

/// 一条控制端连接的反向索引。连接结束（包括读失败、任务取消）时清理。
pub(super) struct Subscription<'a> {
    broker: &'a Broker,
    conn_id: u64,
    codes: Vec<u32>,
}

impl<'a> Subscription<'a> {
    pub(super) fn new(broker: &'a Broker, conn_id: u64) -> Self {
        Self {
            broker,
            conn_id,
            codes: Vec::new(),
        }
    }

    fn remove(&mut self, watchers: &mut Watchers) {
        for code in self.codes.drain(..) {
            if let Entry::Occupied(mut entry) = watchers.entry(code) {
                entry.get_mut().remove(&self.conn_id);
                if entry.get().is_empty() {
                    entry.remove();
                }
            }
        }
    }

    pub(super) fn replace(
        &mut self,
        tx: &SignalTx,
        generation: u32,
        devices: Vec<WatchedDevice>,
    ) -> Result<()> {
        ensure!(
            devices.len() <= MAX_WATCHED_DEVICES,
            "too many watched devices"
        );
        let broker = self.broker;
        // 先验签再查表，伪造的凭证和别的服务器发的凭证都不查询控制码。
        let valid: HashMap<_, _> = devices
            .into_iter()
            .filter(|d| broker.vouches(d.code, &d.resume))
            .map(|d| (d.code, d.resume))
            .collect();
        let mut snapshot = DevicePresence {
            generation,
            ..Default::default()
        };
        let hosts = broker.hosts.lock();
        let reserved = broker.reserved.lock();
        let mut watchers = broker.watchers.lock();
        self.remove(&mut watchers);
        for (code, resume) in valid {
            let known = match hosts.get(&code) {
                Some(h) if h.released => continue,
                Some(h) => Some((&h.secrets.cur, h.ready)),
                None => reserved.get(&code).map(|r| (&r.secrets.cur, false)),
            };
            if let Some((secret, online)) = known {
                if !ct_eq(&resume, &broker.resume_token(code, secret)) {
                    continue;
                }
                if online {
                    snapshot.online.push(code);
                } else {
                    snapshot.offline.push(code);
                }
            }
            // 服务器重启后或保留期已过时没有明文密钥。暂不报告，等被控端回来再核对。
            watchers.entry(code).or_default().insert(
                self.conn_id,
                Watcher {
                    resume,
                    snapshot: tx.presence.clone(),
                },
            );
            self.codes.push(code);
        }
        tx.presence.send_replace(snapshot);
        Ok(())
    }
}

impl Drop for Subscription<'_> {
    fn drop(&mut self) {
        if !self.codes.is_empty() {
            self.remove(&mut self.broker.watchers.lock());
        }
    }
}

impl Broker {
    /// 调用方持有 hosts。换密钥、换控制码时撤回旧状态，旧凭证不再收到后续变化。
    pub(super) fn presence_changed(&self, code: u32, state: Option<(&[u8; 16], bool)>) {
        let mut watchers = self.watchers.lock();
        let Entry::Occupied(mut entry) = watchers.entry(code) else {
            return;
        };
        let current = state.map(|(secret, online)| (self.resume_token(code, secret), online));
        entry.get_mut().retain(|_, watcher| {
            let online = current
                .filter(|(token, _)| ct_eq(token, &watcher.resume))
                .map(|(_, on)| on);
            watcher.snapshot.send_if_modified(|s| {
                let previous = if s.online.contains(&code) {
                    Some(true)
                } else if s.offline.contains(&code) {
                    Some(false)
                } else {
                    None
                };
                if previous == online {
                    return false;
                }
                s.online.retain(|c| *c != code);
                s.offline.retain(|c| *c != code);
                match online {
                    Some(true) => s.online.push(code),
                    Some(false) => s.offline.push(code),
                    None => {}
                }
                true
            });
            online.is_some()
        });
        if entry.get().is_empty() {
            entry.remove();
        }
    }
}
