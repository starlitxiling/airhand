use super::*;
use airhand_proto::signal::{MAX_WATCHED_DEVICES, WatchedDevice};

fn device(broker: &Broker, id: Reclaim) -> WatchedDevice {
    WatchedDevice {
        code: id.code,
        resume: broker.resume_token(id.code, &id.secret),
    }
}

async fn subscribe(ctrl: &mut Signal, generation: u32, devices: Vec<WatchedDevice>) {
    write_msg(
        &mut ctrl.send,
        &ClientMsg::WatchDevices {
            generation,
            devices,
        },
    )
    .await
    .unwrap();
}

async fn snapshot(ctrl: &mut Signal, generation: u32, online: &[u32], offline: &[u32]) {
    let ServerMsg::DevicePresence(mut got) = next(ctrl).await else {
        panic!("expected device presence")
    };
    let sorted = |v: &[u32]| {
        let mut codes = v.to_vec();
        codes.sort_unstable();
        codes
    };
    got.online.sort_unstable();
    got.offline.sort_unstable();
    assert_eq!(
        got,
        DevicePresence {
            generation,
            online: sorted(online),
            offline: sorted(offline)
        }
    );
}

#[tokio::test]
async fn snapshots_follow_hosts_without_creating_sessions_or_waiters() {
    let (broker, cfg) = start().await;
    let (first, a) = register(&cfg, None).await;
    let (second, b) = register(&cfg, None).await;
    let mut ctrl = connect_signal(&cfg, Role::Controller, None).await.unwrap();
    let da = device(&broker, a);
    let db = device(&broker, b);
    second.conn.close(0u32.into(), b"");
    wait_until("second host offline", || broker.stats().0 == 1).await;
    subscribe(&mut ctrl, 1, vec![da, da, db]).await;
    snapshot(&mut ctrl, 1, &[a.code], &[b.code]).await;
    assert_eq!(broker.watchers.lock()[&a.code].len(), 1);

    let (_second, _) = register(&cfg, Some(b)).await;
    snapshot(&mut ctrl, 1, &[a.code, b.code], &[]).await;
    first.conn.close(0u32.into(), b"");
    snapshot(&mut ctrl, 1, &[b.code], &[a.code]).await;
    subscribe(&mut ctrl, 2, vec![da]).await;
    snapshot(&mut ctrl, 2, &[], &[a.code]).await;
    assert!(!broker.watchers.lock().contains_key(&b.code));
    let (_first, _) = register(&cfg, Some(a)).await;
    snapshot(&mut ctrl, 2, &[a.code], &[]).await;
    subscribe(&mut ctrl, 3, vec![]).await;
    snapshot(&mut ctrl, 3, &[], &[]).await;
    assert!(broker.watchers.lock().is_empty());
    assert_eq!(broker.stats().1, 0);
    assert_eq!(waiter_count(&broker), 0);
    assert_eq!(
        broker.failure_count(limiter_key("127.0.0.1".parse().unwrap())),
        0
    );
}

#[tokio::test]
async fn full_token_required_and_rekey_or_release_revokes_existing_watches() {
    let (broker, cfg) = start().await;
    let (mut host, id) = register(&cfg, None).await;
    let old = device(&broker, id);
    let mut ctrl = connect_signal(&cfg, Role::Controller, None).await.unwrap();
    let mut other = connect_signal(&cfg, Role::Controller, None).await.unwrap();
    let mut forged = old;
    forged.resume[0] ^= 1;
    let mut wrong_secret = old;
    wrong_secret.resume[15] ^= 1;
    for (i, invalid) in [forged, wrong_secret].into_iter().enumerate() {
        subscribe(&mut ctrl, i as u32, vec![invalid]).await;
        snapshot(&mut ctrl, i as u32, &[], &[]).await;
        assert!(broker.watchers.lock().is_empty());
    }
    subscribe(&mut ctrl, 2, vec![old]).await;
    subscribe(&mut other, 8, vec![old]).await;
    snapshot(&mut ctrl, 2, &[id.code], &[]).await;
    snapshot(&mut other, 8, &[id.code], &[]).await;
    write_msg(&mut host.send, &ClientMsg::Rekey { secret: id.secret })
        .await
        .unwrap();
    let ServerMsg::Rekeyed { secret } = next(&mut host).await else {
        panic!()
    };
    snapshot(&mut ctrl, 2, &[], &[]).await;
    snapshot(&mut other, 8, &[], &[]).await;
    assert!(broker.watchers.lock().is_empty());
    subscribe(&mut ctrl, 3, vec![old]).await;
    snapshot(&mut ctrl, 3, &[], &[]).await;
    let fresh = device(&broker, Reclaim { secret, ..id });
    subscribe(&mut ctrl, 4, vec![fresh]).await;
    snapshot(&mut ctrl, 4, &[id.code], &[]).await;
    write_msg(&mut host.send, &ClientMsg::Release)
        .await
        .unwrap();
    snapshot(&mut ctrl, 4, &[], &[]).await;
    subscribe(&mut ctrl, 5, vec![fresh]).await;
    snapshot(&mut ctrl, 5, &[], &[]).await;
    assert!(broker.watchers.lock().is_empty());
}

#[tokio::test]
async fn unknown_host_must_revalidate_on_return_and_watches_are_bounded() {
    let (broker, cfg) = start().await;
    let (host, id) = register_with(&cfg, None, true).await;
    let d = device(&broker, id);
    host.conn.close(0u32.into(), b"");
    wait_until("host offline", || broker.stats().0 == 0).await;
    broker.reserved.lock().clear();

    let mut ctrl = connect_signal(&cfg, Role::Controller, None).await.unwrap();
    subscribe(&mut ctrl, 1, vec![d]).await;
    snapshot(&mut ctrl, 1, &[], &[]).await;
    let (_host, _) = register_with(&cfg, Some(id), true).await;
    snapshot(&mut ctrl, 1, &[id.code], &[]).await;
    // 原连接还没超时就换密钥顶替它。原连接稍后清理也不能把旧凭证当成有效。
    let (_new, new_id) = register_full(&cfg, Some(id), true, true).await;
    assert_ne!(id.secret, new_id.secret);
    snapshot(&mut ctrl, 1, &[], &[]).await;
    assert!(broker.watchers.lock().is_empty());
    subscribe(&mut ctrl, 2, vec![device(&broker, new_id)]).await;
    snapshot(&mut ctrl, 2, &[id.code], &[]).await;
    subscribe(&mut ctrl, 3, vec![d; MAX_WATCHED_DEVICES + 1]).await;
    timeout(Duration::from_secs(5), ctrl.conn.closed())
        .await
        .unwrap();
    assert!(broker.watchers.lock().is_empty());
}

#[tokio::test]
async fn controller_restores_the_latest_watch_on_a_new_signal_connection() {
    let (endpoint, _) = test_endpoint();
    let cfg = LinkConfig::new(
        endpoint.local_addr().unwrap().to_string(),
        "",
        "test",
        "test",
    )
    .unwrap();
    let broker = Broker::new(test_config(None)).unwrap();
    let (sent, mut received) = mpsc::unbounded_channel();
    let svc = ControllerService::start(
        Arc::new(cfg),
        tokio::runtime::Handle::current(),
        Arc::new(|_| {}),
        Arc::new(|_| panic!("not a reconnect notification")),
        Identity::generate(),
    );
    let d = WatchedDevice {
        code: 123456,
        resume: broker.resume_token(123456, &[2; 16]),
    };
    svc.watch_devices(1, vec![], |_| panic!("stale subscription"))
        .unwrap();
    svc.watch_devices(2, vec![d], move |s| {
        sent.send(s.clone()).unwrap();
    })
    .unwrap();
    for _ in 0..2 {
        let conn = timeout(Duration::from_secs(5), endpoint.accept())
            .await
            .unwrap()
            .unwrap()
            .await
            .unwrap();
        let peer = conn.remote_address();
        let b = broker.clone();
        let c = conn.clone();
        let handler = tokio::spawn(async move { b.handle_conn(c, peer).await });
        let s = timeout(Duration::from_secs(5), received.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            s,
            DevicePresence {
                generation: 2,
                ..Default::default()
            }
        );
        assert_eq!(broker.watchers.lock()[&d.code].len(), 1);
        conn.close(0u32.into(), b"reconnect");
        let _ = timeout(Duration::from_secs(5), handler)
            .await
            .unwrap()
            .unwrap();
        assert!(broker.watchers.lock().is_empty());
    }
}
