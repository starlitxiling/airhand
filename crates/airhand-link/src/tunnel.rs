//! 端到端加密本地 TCP 端口映射（控制端 [`ControllerTunnels`] ⇄ 被控端 [`HostTunnels`]）：
//!
//! * 控制端在本机 `127.0.0.1:<local_port>` 监听接入连接，为每条 TCP 连接分配递增 `conn_id`；
//! * 被控端仅允许连接自身回环地址（`127.0.0.1` 或 `::1`），防止会话被滥用为内网任意跳板；
//! * 每条连接独立维护 [`TUNNEL_WINDOW`]（`512 KiB`）滑动接收窗口（`Credit`），大流量下载不会耗尽内存或饿死同会话剪贴板。

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use airhand_proto::tools::{
    MAX_TUNNEL_CONNS, TUNNEL_CHUNK, TUNNEL_WINDOW, TunnelCtrlMsg, TunnelHostMsg,
};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::AbortHandle;
use tracing::debug;

use crate::Problem;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const READ_BUF: usize = 32 * 1024;

pub type BoxBoolFuture = Pin<Box<dyn Future<Output = bool> + Send>>;
pub type CtrlSendFn = Arc<dyn Fn(TunnelCtrlMsg) -> BoxBoolFuture + Send + Sync>;
pub type HostSendFn = Arc<dyn Fn(TunnelHostMsg) -> BoxBoolFuture + Send + Sync>;

/// 校验并规范化被控端回环目标地址（仅允许本机回环）。
pub fn sanitize_loopback_host(raw: Option<&str>) -> Result<String, Problem> {
    let trimmed = raw.unwrap_or("").trim();
    match trimmed {
        "" | "127.0.0.1" | "localhost" => Ok("127.0.0.1".to_string()),
        "::1" | "[::1]" => Ok("::1".to_string()),
        _ => Err(Problem::failed(
            "port forwarding target must be loopback (127.0.0.1, localhost, or ::1)",
        )),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PortForwardInfo {
    pub id: u32,
    pub local_port: u16,
    pub remote_host: String,
    pub remote_port: u16,
    pub active_conns: u32,
    pub bytes_up: u64,
    pub bytes_down: u64,
}

struct ForwardRule {
    id: u32,
    local_port: u16,
    remote_host: String,
    remote_port: u16,
    active_conns: Arc<AtomicU32>,
    bytes_up: Arc<AtomicU64>,
    bytes_down: Arc<AtomicU64>,
    accept_task: AbortHandle,
}

impl ForwardRule {
    fn snapshot(&self) -> PortForwardInfo {
        PortForwardInfo {
            id: self.id,
            local_port: self.local_port,
            remote_host: self.remote_host.clone(),
            remote_port: self.remote_port,
            active_conns: self.active_conns.load(Ordering::Relaxed),
            bytes_up: self.bytes_up.load(Ordering::Relaxed),
            bytes_down: self.bytes_down.load(Ordering::Relaxed),
        }
    }
}

enum Inbound {
    Data(Vec<u8>),
    Eof,
    Close,
}

struct ActiveConn {
    rule_id: u32,
    opened: Option<oneshot::Sender<Result<(), String>>>,
    inbound: mpsc::UnboundedSender<Inbound>,
    queued_bytes: Arc<AtomicU64>,
    credit: watch::Sender<u64>,
    granted: u64,
    task: AbortHandle,
}

pub struct ControllerTunnels {
    rt: tokio::runtime::Handle,
    send: CtrlSendFn,
    next_rule: AtomicU32,
    next_conn: AtomicU32,
    rules: Mutex<HashMap<u32, ForwardRule>>,
    conns: Arc<Mutex<HashMap<u32, ActiveConn>>>,
}

impl ControllerTunnels {
    pub fn new(rt: tokio::runtime::Handle, send: CtrlSendFn) -> Arc<Self> {
        Arc::new(Self {
            rt,
            send,
            next_rule: AtomicU32::new(1),
            next_conn: AtomicU32::new(1),
            rules: Mutex::new(HashMap::new()),
            conns: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub async fn add(
        self: &Arc<Self>,
        local_port: u16,
        remote_host: Option<String>,
        remote_port: u16,
    ) -> Result<PortForwardInfo, Problem> {
        if remote_port == 0 {
            return Err(Problem::failed("remote port must be between 1 and 65535"));
        }
        let target_host = sanitize_loopback_host(remote_host.as_deref())?;
        let listener = TcpListener::bind(("127.0.0.1", local_port))
            .await
            .map_err(|e| Problem::failed(format!("can't bind 127.0.0.1:{local_port}: {e}")))?;
        let bound_port = listener
            .local_addr()
            .map_err(|e| Problem::failed(e.to_string()))?
            .port();

        let id = self.next_rule.fetch_add(1, Ordering::Relaxed);
        let active_conns = Arc::new(AtomicU32::new(0));
        let bytes_up = Arc::new(AtomicU64::new(0));
        let bytes_down = Arc::new(AtomicU64::new(0));

        let this = Arc::downgrade(self);
        let host_clone = target_host.clone();
        let active_c = active_conns.clone();
        let up_c = bytes_up.clone();
        let down_c = bytes_down.clone();

        let task = self.rt.spawn(async move {
            loop {
                let Ok((tcp, _)) = listener.accept().await else {
                    break;
                };
                let Some(tunnels) = this.upgrade() else {
                    break;
                };
                if tunnels.conns.lock().unwrap().len() >= MAX_TUNNEL_CONNS {
                    drop(tcp);
                    continue;
                }
                tunnels.spawn_client_conn(
                    id,
                    tcp,
                    host_clone.clone(),
                    remote_port,
                    active_c.clone(),
                    up_c.clone(),
                    down_c.clone(),
                );
            }
        });

        let rule = ForwardRule {
            id,
            local_port: bound_port,
            remote_host: target_host,
            remote_port,
            active_conns,
            bytes_up,
            bytes_down,
            accept_task: task.abort_handle(),
        };
        let info = rule.snapshot();
        self.rules.lock().unwrap().insert(id, rule);
        Ok(info)
    }

    fn spawn_client_conn(
        self: &Arc<Self>,
        rule_id: u32,
        tcp: TcpStream,
        target_host: String,
        target_port: u16,
        active_conns: Arc<AtomicU32>,
        bytes_up: Arc<AtomicU64>,
        bytes_down: Arc<AtomicU64>,
    ) {
        let _ = tcp.set_nodelay(true);
        let conn_id = self.next_conn.fetch_add(1, Ordering::Relaxed);
        let (open_tx, open_rx) = oneshot::channel();
        let (in_tx, mut in_rx) = mpsc::unbounded_channel::<Inbound>();
        let queued_bytes = Arc::new(AtomicU64::new(0));
        let initial_credit = u64::from(TUNNEL_WINDOW);
        let (credit_tx, mut credit_rx) = watch::channel(initial_credit);

        active_conns.fetch_add(1, Ordering::Relaxed);
        let send = self.send.clone();
        let conns_map = self.conns.clone();
        let qb_down = queued_bytes.clone();

        let task = self.rt.spawn(async move {
            struct Guard {
                conn_id: u32,
                conns: Arc<Mutex<HashMap<u32, ActiveConn>>>,
                active: Arc<AtomicU32>,
            }
            impl Drop for Guard {
                fn drop(&mut self) {
                    self.conns.lock().unwrap().remove(&self.conn_id);
                    self.active.fetch_sub(1, Ordering::Relaxed);
                }
            }
            let _guard = Guard {
                conn_id,
                conns: conns_map,
                active: active_conns,
            };

            if !(send)(TunnelCtrlMsg::Open {
                conn_id,
                target_host,
                target_port,
            })
            .await
            {
                return;
            }
            match tokio::time::timeout(CONNECT_TIMEOUT, open_rx).await {
                Ok(Ok(Ok(()))) => {}
                _ => {
                    let _ = (send)(TunnelCtrlMsg::Close { conn_id }).await;
                    return;
                }
            }

            let (abort_tx, mut abort_rx1) = watch::channel(false);
            let mut abort_rx2 = abort_tx.subscribe();
            let (mut rd, mut wr) = tcp.into_split();
            let send_up = send.clone();
            let abort_up = abort_tx.clone();
            let up_task = async move {
                let mut sent_total: u64 = 0;
                let mut buf = vec![0u8; READ_BUF.min(TUNNEL_CHUNK)];
                loop {
                    while *credit_rx.borrow() <= sent_total {
                        tokio::select! {
                            r = credit_rx.changed() => if r.is_err() { return; },
                            _ = abort_rx1.wait_for(|a| *a) => return,
                        }
                    }
                    let avail = (*credit_rx.borrow() - sent_total) as usize;
                    let max_read = buf.len().min(avail);
                    let read_res = tokio::select! {
                        r = rd.read(&mut buf[..max_read]) => r,
                        _ = abort_rx1.wait_for(|a| *a) => return,
                    };
                    match read_res {
                        Ok(0) => {
                            let _ = (send_up)(TunnelCtrlMsg::Eof { conn_id }).await;
                            return;
                        }
                        Err(_) => {
                            let _ = abort_up.send_replace(true);
                            let _ = (send_up)(TunnelCtrlMsg::Close { conn_id }).await;
                            return;
                        }
                        Ok(n) => {
                            sent_total += n as u64;
                            bytes_up.fetch_add(n as u64, Ordering::Relaxed);
                            if !(send_up)(TunnelCtrlMsg::Data {
                                conn_id,
                                data: buf[..n].to_vec(),
                            })
                            .await
                            {
                                let _ = abort_up.send_replace(true);
                                return;
                            }
                        }
                    }
                }
            };

            let send_credit = send.clone();
            let down_task = async move {
                let mut uncredited: u32 = 0;
                loop {
                    let msg = tokio::select! {
                        m = in_rx.recv() => m,
                        _ = abort_rx2.wait_for(|a| *a) => break,
                    };
                    let Some(msg) = msg else { break };
                    match msg {
                        Inbound::Data(chunk) => {
                            let len = chunk.len();
                            qb_down.fetch_sub(len as u64, Ordering::Relaxed);
                            if wr.write_all(&chunk).await.is_err() {
                                let _ = abort_tx.send_replace(true);
                                let _ = (send_credit)(TunnelCtrlMsg::Close { conn_id }).await;
                                return;
                            }
                            bytes_down.fetch_add(len as u64, Ordering::Relaxed);
                            uncredited = uncredited.saturating_add(len as u32);
                            if uncredited >= TUNNEL_WINDOW / 2 {
                                let grant = std::mem::replace(&mut uncredited, 0);
                                if !(send_credit)(TunnelCtrlMsg::Credit {
                                    conn_id,
                                    bytes: grant,
                                })
                                .await
                                {
                                    let _ = abort_tx.send_replace(true);
                                    return;
                                }
                            }
                        }
                        Inbound::Eof => {
                            let _ = wr.shutdown().await;
                            return;
                        }
                        Inbound::Close => {
                            let _ = abort_tx.send_replace(true);
                            let _ = wr.shutdown().await;
                            return;
                        }
                    }
                }
            };

            let _ = tokio::join!(up_task, down_task);
        });

        self.conns.lock().unwrap().insert(
            conn_id,
            ActiveConn {
                rule_id,
                opened: Some(open_tx),
                inbound: in_tx,
                queued_bytes,
                credit: credit_tx,
                granted: initial_credit,
                task: task.abort_handle(),
            },
        );
    }

    pub fn list(&self) -> Vec<PortForwardInfo> {
        let mut list: Vec<_> = self
            .rules
            .lock()
            .unwrap()
            .values()
            .map(ForwardRule::snapshot)
            .collect();
        list.sort_by_key(|r| r.id);
        list
    }

    pub fn remove(&self, id: u32) -> bool {
        let removed = self.rules.lock().unwrap().remove(&id);
        let Some(rule) = removed else {
            return false;
        };
        rule.accept_task.abort();
        let mut conns = self.conns.lock().unwrap();
        let to_close: Vec<u32> = conns
            .iter()
            .filter_map(|(cid, c)| (c.rule_id == id).then_some(*cid))
            .collect();
        for cid in to_close {
            if let Some(c) = conns.remove(&cid) {
                c.task.abort();
                let send = self.send.clone();
                self.rt.spawn(async move {
                    let _ = (send)(TunnelCtrlMsg::Close { conn_id: cid }).await;
                });
            }
        }
        true
    }

    pub fn handle_host_msg(&self, msg: TunnelHostMsg) {
        match msg {
            TunnelHostMsg::Opened {
                conn_id,
                ok,
                detail,
            } => {
                if let Some(c) = self.conns.lock().unwrap().get_mut(&conn_id)
                    && let Some(tx) = c.opened.take()
                {
                    let _ = tx.send(if ok {
                        Ok(())
                    } else {
                        Err(detail.unwrap_or_else(|| "remote connect failed".into()))
                    });
                }
            }
            TunnelHostMsg::Data { conn_id, data } => {
                if data.is_empty() || data.len() > TUNNEL_CHUNK * 2 {
                    return;
                }
                let entry = self
                    .conns
                    .lock()
                    .unwrap()
                    .get(&conn_id)
                    .map(|c| (c.inbound.clone(), c.queued_bytes.clone()));
                if let Some((tx, qb)) = entry {
                    let prev = qb.fetch_add(data.len() as u64, Ordering::Relaxed);
                    if prev + data.len() as u64 > u64::from(TUNNEL_WINDOW) * 2
                        || tx.send(Inbound::Data(data)).is_err()
                    {
                        if let Some(c) = self.conns.lock().unwrap().remove(&conn_id) {
                            c.task.abort();
                        }
                    }
                }
            }
            TunnelHostMsg::Credit { conn_id, bytes } => {
                if let Some(c) = self.conns.lock().unwrap().get_mut(&conn_id) {
                    c.granted = c.granted.saturating_add(u64::from(bytes));
                    let _ = c.credit.send_replace(c.granted);
                }
            }
            TunnelHostMsg::Eof { conn_id } => {
                let tx = self
                    .conns
                    .lock()
                    .unwrap()
                    .get(&conn_id)
                    .map(|c| c.inbound.clone());
                if let Some(tx) = tx {
                    let _ = tx.send(Inbound::Eof);
                }
            }
            TunnelHostMsg::Close { conn_id, detail } => {
                debug!(conn_id, ?detail, "remote closed forwarded connection");
                let tx = {
                    let mut g = self.conns.lock().unwrap();
                    if let Some(c) = g.get_mut(&conn_id)
                        && let Some(open) = c.opened.take()
                    {
                        let _ = open.send(Err(detail.unwrap_or_else(|| "closed".into())));
                    }
                    g.get(&conn_id).map(|c| c.inbound.clone())
                };
                if let Some(tx) = tx {
                    let _ = tx.send(Inbound::Close);
                }
            }
        }
    }

    pub fn close(&self) {
        for (_, rule) in self.rules.lock().unwrap().drain() {
            rule.accept_task.abort();
        }
        for (_, conn) in self.conns.lock().unwrap().drain() {
            conn.task.abort();
        }
    }
}

impl Drop for ControllerTunnels {
    fn drop(&mut self) {
        self.close();
    }
}

// ───────────────────────────── 被控端回环连接代理 ─────────────────────────────

struct HostConn {
    inbound: mpsc::UnboundedSender<Inbound>,
    queued_bytes: Arc<AtomicU64>,
    credit: watch::Sender<u64>,
    granted: u64,
    task: AbortHandle,
}

pub struct HostTunnels {
    rt: tokio::runtime::Handle,
    send: HostSendFn,
    conns: Arc<Mutex<HashMap<u32, HostConn>>>,
}

impl HostTunnels {
    pub fn new(rt: tokio::runtime::Handle, send: HostSendFn) -> Self {
        Self {
            rt,
            send,
            conns: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn handle(&self, msg: TunnelCtrlMsg) {
        match msg {
            TunnelCtrlMsg::Open {
                conn_id,
                target_host,
                target_port,
            } => self.open_conn(conn_id, target_host, target_port),
            TunnelCtrlMsg::Data { conn_id, data } => {
                if data.is_empty() || data.len() > TUNNEL_CHUNK * 2 {
                    return;
                }
                let entry = self
                    .conns
                    .lock()
                    .unwrap()
                    .get(&conn_id)
                    .map(|c| (c.inbound.clone(), c.queued_bytes.clone()));
                if let Some((tx, qb)) = entry {
                    let prev = qb.fetch_add(data.len() as u64, Ordering::Relaxed);
                    if prev + data.len() as u64 > u64::from(TUNNEL_WINDOW) * 2
                        || tx.send(Inbound::Data(data)).is_err()
                    {
                        if let Some(c) = self.conns.lock().unwrap().remove(&conn_id) {
                            c.task.abort();
                        }
                    }
                }
            }
            TunnelCtrlMsg::Credit { conn_id, bytes } => {
                if let Some(c) = self.conns.lock().unwrap().get_mut(&conn_id) {
                    c.granted = c.granted.saturating_add(u64::from(bytes));
                    let _ = c.credit.send_replace(c.granted);
                }
            }
            TunnelCtrlMsg::Eof { conn_id } => {
                let tx = self
                    .conns
                    .lock()
                    .unwrap()
                    .get(&conn_id)
                    .map(|c| c.inbound.clone());
                if let Some(tx) = tx {
                    let _ = tx.send(Inbound::Eof);
                }
            }
            TunnelCtrlMsg::Close { conn_id } => {
                let tx = self
                    .conns
                    .lock()
                    .unwrap()
                    .get(&conn_id)
                    .map(|c| c.inbound.clone());
                if let Some(tx) = tx {
                    let _ = tx.send(Inbound::Close);
                }
            }
        }
    }

    fn open_conn(&self, conn_id: u32, target_host: String, target_port: u16) {
        let host = match sanitize_loopback_host(Some(&target_host)) {
            Ok(h) if target_port > 0 => h,
            Ok(_) => {
                let send = self.send.clone();
                self.rt.spawn(async move {
                    let _ = (send)(TunnelHostMsg::Opened {
                        conn_id,
                        ok: false,
                        detail: Some("invalid port 0".into()),
                    })
                    .await;
                });
                return;
            }
            Err(e) => {
                let send = self.send.clone();
                self.rt.spawn(async move {
                    let _ = (send)(TunnelHostMsg::Opened {
                        conn_id,
                        ok: false,
                        detail: Some(e.to_string()),
                    })
                    .await;
                });
                return;
            }
        };

        if self.conns.lock().unwrap().len() >= MAX_TUNNEL_CONNS {
            let send = self.send.clone();
            self.rt.spawn(async move {
                let _ = (send)(TunnelHostMsg::Opened {
                    conn_id,
                    ok: false,
                    detail: Some("too many active tunnel connections".into()),
                })
                .await;
            });
            return;
        }

        let (in_tx, mut in_rx) = mpsc::unbounded_channel::<Inbound>();
        let queued_bytes = Arc::new(AtomicU64::new(0));
        let initial_credit = u64::from(TUNNEL_WINDOW);
        let (credit_tx, mut credit_rx) = watch::channel(initial_credit);
        let send = self.send.clone();
        let conns_map = self.conns.clone();
        let qb_up = queued_bytes.clone();

        let task = self.rt.spawn(async move {
            struct Guard {
                conn_id: u32,
                conns: Arc<Mutex<HashMap<u32, HostConn>>>,
            }
            impl Drop for Guard {
                fn drop(&mut self) {
                    self.conns.lock().unwrap().remove(&self.conn_id);
                }
            }
            let _guard = Guard {
                conn_id,
                conns: conns_map,
            };

            let connected =
                tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((host.as_str(), target_port)))
                    .await;
            let tcp = match connected {
                Ok(Ok(s)) => s,
                Ok(Err(e)) => {
                    let _ = (send)(TunnelHostMsg::Opened {
                        conn_id,
                        ok: false,
                        detail: Some(e.to_string()),
                    })
                    .await;
                    return;
                }
                Err(_) => {
                    let _ = (send)(TunnelHostMsg::Opened {
                        conn_id,
                        ok: false,
                        detail: Some("connect timed out".into()),
                    })
                    .await;
                    return;
                }
            };
            let _ = tcp.set_nodelay(true);
            if !(send)(TunnelHostMsg::Opened {
                conn_id,
                ok: true,
                detail: None,
            })
            .await
            {
                return;
            }

            let (abort_tx, mut abort_rx1) = watch::channel(false);
            let mut abort_rx2 = abort_tx.subscribe();
            let (mut rd, mut wr) = tcp.into_split();
            let send_down = send.clone();
            let abort_down = abort_tx.clone();
            let down_task = async move {
                let mut sent_total: u64 = 0;
                let mut buf = vec![0u8; READ_BUF.min(TUNNEL_CHUNK)];
                loop {
                    while *credit_rx.borrow() <= sent_total {
                        tokio::select! {
                            r = credit_rx.changed() => if r.is_err() { return; },
                            _ = abort_rx1.wait_for(|a| *a) => return,
                        }
                    }
                    let avail = (*credit_rx.borrow() - sent_total) as usize;
                    let max_read = buf.len().min(avail);
                    let read_res = tokio::select! {
                        r = rd.read(&mut buf[..max_read]) => r,
                        _ = abort_rx1.wait_for(|a| *a) => return,
                    };
                    match read_res {
                        Ok(0) => {
                            let _ = (send_down)(TunnelHostMsg::Eof { conn_id }).await;
                            return;
                        }
                        Err(_) => {
                            let _ = abort_down.send_replace(true);
                            let _ = (send_down)(TunnelHostMsg::Close {
                                conn_id,
                                detail: None,
                            })
                            .await;
                            return;
                        }
                        Ok(n) => {
                            sent_total += n as u64;
                            if !(send_down)(TunnelHostMsg::Data {
                                conn_id,
                                data: buf[..n].to_vec(),
                            })
                            .await
                            {
                                let _ = abort_down.send_replace(true);
                                return;
                            }
                        }
                    }
                }
            };

            let send_credit = send.clone();
            let up_task = async move {
                let mut uncredited: u32 = 0;
                loop {
                    let msg = tokio::select! {
                        m = in_rx.recv() => m,
                        _ = abort_rx2.wait_for(|a| *a) => break,
                    };
                    let Some(msg) = msg else { break };
                    match msg {
                        Inbound::Data(chunk) => {
                            let len = chunk.len();
                            qb_up.fetch_sub(len as u64, Ordering::Relaxed);
                            if wr.write_all(&chunk).await.is_err() {
                                let _ = abort_tx.send_replace(true);
                                let _ = (send_credit)(TunnelHostMsg::Close {
                                    conn_id,
                                    detail: None,
                                })
                                .await;
                                return;
                            }
                            uncredited = uncredited.saturating_add(len as u32);
                            if uncredited >= TUNNEL_WINDOW / 2 {
                                let grant = std::mem::replace(&mut uncredited, 0);
                                if !(send_credit)(TunnelHostMsg::Credit {
                                    conn_id,
                                    bytes: grant,
                                })
                                .await
                                {
                                    let _ = abort_tx.send_replace(true);
                                    return;
                                }
                            }
                        }
                        Inbound::Eof => {
                            let _ = wr.shutdown().await;
                            return;
                        }
                        Inbound::Close => {
                            let _ = abort_tx.send_replace(true);
                            let _ = wr.shutdown().await;
                            return;
                        }
                    }
                }
            };

            let _ = tokio::join!(down_task, up_task);
        });

        self.conns.lock().unwrap().insert(
            conn_id,
            HostConn {
                inbound: in_tx,
                queued_bytes,
                credit: credit_tx,
                granted: initial_credit,
                task: task.abort_handle(),
            },
        );
    }

    pub fn close(&self) {
        for (_, c) in self.conns.lock().unwrap().drain() {
            c.task.abort();
        }
    }
}

impl Drop for HostTunnels {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_loopback_targets_are_accepted() {
        assert_eq!(sanitize_loopback_host(None).unwrap(), "127.0.0.1");
        assert_eq!(
            sanitize_loopback_host(Some("localhost")).unwrap(),
            "127.0.0.1"
        );
        assert_eq!(sanitize_loopback_host(Some("[::1]")).unwrap(), "::1");
        assert!(sanitize_loopback_host(Some("192.168.1.1")).is_err());
        assert!(sanitize_loopback_host(Some("example.com")).is_err());
    }

    #[tokio::test]
    async fn tcp_port_forward_streams_beyond_credit_window_losslessly() {
        // Start a real target TCP echo server on an ephemeral port
        let echo_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let target_port = echo_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = echo_listener.accept().await {
                tokio::spawn(async move {
                    let (mut r, mut w) = sock.split();
                    let _ = tokio::io::copy(&mut r, &mut w).await;
                });
            }
        });

        let rt = tokio::runtime::Handle::current();
        let (c2h_tx, mut c2h_rx) = mpsc::channel::<TunnelCtrlMsg>(64);
        let (h2c_tx, mut h2c_rx) = mpsc::channel::<TunnelHostMsg>(64);

        let ctrl = ControllerTunnels::new(
            rt.clone(),
            Arc::new(move |m| {
                let tx = c2h_tx.clone();
                Box::pin(async move { tx.send(m).await.is_ok() })
            }),
        );
        let host = Arc::new(HostTunnels::new(
            rt.clone(),
            Arc::new(move |m| {
                let tx = h2c_tx.clone();
                Box::pin(async move { tx.send(m).await.is_ok() })
            }),
        ));

        let host_pump = host.clone();
        tokio::spawn(async move {
            while let Some(m) = c2h_rx.recv().await {
                host_pump.handle(m);
            }
        });
        let ctrl_pump = ctrl.clone();
        tokio::spawn(async move {
            while let Some(m) = h2c_rx.recv().await {
                ctrl_pump.handle_host_msg(m);
            }
        });

        let rule = ctrl.add(0, Some("localhost".into()), target_port).await.unwrap();
        assert_ne!(rule.local_port, 0);

        // Send 1.5 MiB (> 3 * TUNNEL_WINDOW) to exercise sliding-window Credit grants in both directions!
        let payload: Vec<u8> = (0..(1536 * 1024)).map(|i| ((i * 31 + 7) & 0xFF) as u8).collect();
        let mut client = TcpStream::connect(("127.0.0.1", rule.local_port)).await.unwrap();
        let (mut rd, mut wr) = client.split();
        let expected = payload.clone();
        let writer = async move {
            wr.write_all(&payload).await.unwrap();
            wr.shutdown().await.unwrap();
        };
        let reader = async move {
            let mut got = Vec::with_capacity(expected.len());
            rd.read_to_end(&mut got).await.unwrap();
            got
        };
        let ((), received) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(writer, reader)
        })
        .await
        .unwrap();
        assert_eq!(received.len(), 1536 * 1024);
        assert_eq!(received, (0..(1536 * 1024)).map(|i| ((i * 31 + 7) & 0xFF) as u8).collect::<Vec<u8>>());

        assert!(ctrl.remove(rule.id));
        assert!(ctrl.list().is_empty());
    }
}
