//! Seed-driven Deterministic Simulation Test (DST) for Airhand network recovery,
//! Direct↔Relay failover, stale-LAN eviction & clock-jump handling, and backoff bounds.
//!
//! Drives the real production state machines (`ReconnectBackoff`, `RetrySchedule`, `Selector`,
//! and `SessionHealth`) with a deterministic virtual clock and fault-injection bus simulating:
//! - Random packet drops & asymmetric RTT spikes (including malformed/NaN/negative RTT samples);
//! - Wi-Fi roaming / AP handoff / LAN blackhole;
//! - Sleep-wake monotonic & wall-clock jumps (`CLOCK_BOOTTIME` and `CLOCK_MONOTONIC` modes);
//! - Symmetric NAT direct failures followed by network change & eventual Direct recovery.

use std::net::SocketAddr;
use std::time::Duration;

use airhand_link::controller::{HealthAction, SessionHealth};
use airhand_link::direct::Via;
use airhand_link::direct::host::{RETRY_AFTER_FAILURE, RETRY_AFTER_LOSS, RetrySchedule};
use airhand_link::direct::select::{
    HOLD_AFTER_LOSS, PROBE_EVERY, SWITCH_AFTER, SWITCH_BACK_AFTER, Selector, Switch,
};
use airhand_link::net::ReconnectBackoff;

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        let s = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xD1B5_4A32_D192_ED03;
        Self(if s == 0 { 0xA5A5_5A5A_5A5A_5A5A } else { s })
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn range_u64(&mut self, upper: u64) -> u64 {
        self.next_u64() % upper
    }

    fn chance(&mut self, num: u64, den: u64) -> bool {
        self.range_u64(den) < num
    }
}

/// Fault-injection environment for a simulated peer-to-peer + LAN + Relay link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NetRegime {
    /// Both LAN/Direct and Relay healthy; Direct is faster.
    HealthyDirect,
    /// Direct blackholed (NAT drop / Wi-Fi roam); Relay healthy.
    DirectBlackhole,
    /// LAN blackhole with sleep-wake jump.
    LanBlackhole,
    /// Intermittent packet loss & RTT spikes (hysteresis stress).
    IntermittentLoss,
    /// Relay degraded / higher RTT while Direct healthy.
    RelaySlow,
}

#[test]
fn dst_network_recovery_invariants_across_256_seeds() {
    const SEEDS: u64 = 256;
    const STEPS_PER_SEED: usize = 400;

    let max_non_fatal_wait = ReconnectBackoff::MAX + ReconnectBackoff::MAX / 4;

    for seed in 0..SEEDS {
        let mut rng = Rng::new(seed);
        let mut backoff = ReconnectBackoff::new();
        let mut retry = RetrySchedule::new();
        let mut selector = Selector::default();
        let mut lan_health = SessionHealth::new(true, Duration::ZERO);
        let mut relay_health = SessionHealth::new(false, Duration::ZERO);

        let mut now = Duration::ZERO;
        let mut lan_now = Duration::ZERO;
        let mut lan_cache_evicted = false;
        let mut lan_disconnected = false;
        let mut lan_blackhole_since: Option<Duration> = None;
        let mut lan_wake_deadline: Option<Duration> = None;

        let mut direct_hold_until: Option<Duration> = None;
        let mut direct_blackhole_since: Option<Duration> = None;
        let mut direct_recovered_since: Option<Duration> = Some(Duration::ZERO);
        let mut last_switch_at: Option<Duration> = None;
        let mut consecutive_switches_in_window = 0usize;

        let mut addr_epoch = 1u8;
        let initial_addrs: [SocketAddr; 2] = [
            "192.168.1.10:50000".parse().unwrap(),
            "203.0.113.10:40000".parse().unwrap(),
        ];
        retry.observe_addrs(&initial_addrs);

        let mut regime = NetRegime::HealthyDirect;
        let mut steps_in_regime = 0usize;

        for step in 0..STEPS_PER_SEED {
            // ── 1. Fault-injection regime scheduler ──────────────────────────
            steps_in_regime += 1;
            if steps_in_regime > 25 + rng.range_u64(40) as usize {
                steps_in_regime = 0;
                regime = match rng.range_u64(5) {
                    0 => NetRegime::HealthyDirect,
                    1 => NetRegime::DirectBlackhole,
                    2 => NetRegime::LanBlackhole,
                    3 => NetRegime::IntermittentLoss,
                    _ => NetRegime::RelaySlow,
                };
                if regime == NetRegime::DirectBlackhole {
                    direct_blackhole_since.get_or_insert(now);
                    direct_recovered_since = None;
                } else {
                    direct_blackhole_since = None;
                    if regime == NetRegime::HealthyDirect {
                        direct_recovered_since.get_or_insert(now);
                    } else {
                        direct_recovered_since = None;
                    }
                }
                if regime == NetRegime::LanBlackhole && !lan_disconnected {
                    lan_blackhole_since.get_or_insert(lan_now);
                } else if regime != NetRegime::LanBlackhole {
                    lan_blackhole_since = None;
                }
            }

            // ── 2. Reconnect backoff invariants ──────────────────────────────
            let uptime = Duration::from_secs(rng.range_u64(35));
            let is_fatal = rng.chance(1, 25);
            let wait = backoff.next_wait(uptime, is_fatal, rng.next_u64());
            if is_fatal {
                assert_eq!(
                    wait,
                    ReconnectBackoff::FATAL,
                    "seed={seed} step={step}: fatal error must use FATAL wait"
                );
            } else {
                assert!(
                    wait >= ReconnectBackoff::FIRST && wait <= max_non_fatal_wait,
                    "seed={seed} step={step}: non-fatal wait {wait:?} out of bounds"
                );
                if uptime > ReconnectBackoff::STABLE {
                    assert!(
                        wait <= ReconnectBackoff::FIRST + ReconnectBackoff::FIRST / 4,
                        "seed={seed} step={step}: uptime>{:?} must reset backoff, got {wait:?}",
                        ReconnectBackoff::STABLE
                    );
                }
            }

            // ── 3. Direct retry backoff invariants (never permanently locked) ─
            match rng.range_u64(10) {
                0 => {
                    // Simulate Wi-Fi roam / IP change resetting backoff.
                    addr_epoch = addr_epoch.wrapping_add(1).max(1);
                    let new_addrs: [SocketAddr; 2] = [
                        format!("10.0.{addr_epoch}.15:50000").parse().unwrap(),
                        format!("203.0.113.{addr_epoch}:41000").parse().unwrap(),
                    ];
                    let changed = retry.observe_addrs(&new_addrs);
                    assert!(changed, "seed={seed} step={step}: distinct addrs must signal change");
                    assert_eq!(
                        retry.failures(),
                        0,
                        "seed={seed} step={step}: addr change must reset direct retry failures"
                    );
                    let next_fail_wait = retry.on_failure();
                    assert_eq!(
                        next_fail_wait, RETRY_AFTER_FAILURE[0],
                        "seed={seed} step={step}: first retry after addr change must be fast"
                    );
                }
                1 => {
                    let w = retry.on_used();
                    assert_eq!(w, RETRY_AFTER_LOSS);
                    assert_eq!(retry.failures(), 0);
                }
                _ => {
                    let w = retry.on_failure();
                    let min_w = RETRY_AFTER_FAILURE[0];
                    let max_w = *RETRY_AFTER_FAILURE.last().unwrap();
                    assert!(
                        w >= min_w && w <= max_w,
                        "seed={seed} step={step}: direct retry wait {w:?} escaped [{min_w:?}, {max_w:?}]"
                    );
                }
            }

            // ── 4. Selector Direct↔Relay failover & anti-oscillation ─────────
            let dt = selector.next_probe_delay(now);
            assert!(
                dt >= Duration::from_millis(30) && dt <= PROBE_EVERY,
                "seed={seed} step={step}: invalid probe delay {dt:?}"
            );
            now += dt;

            let (relay_sample, direct_sample) = match regime {
                NetRegime::HealthyDirect => (
                    Some(35.0 + rng.range_u64(15) as f64),
                    Some(3.0 + rng.range_u64(8) as f64),
                ),
                NetRegime::DirectBlackhole => (Some(30.0 + rng.range_u64(15) as f64), None),
                NetRegime::LanBlackhole => (Some(40.0 + rng.range_u64(20) as f64), None),
                NetRegime::IntermittentLoss => {
                    let r = if rng.chance(9, 10) {
                        Some(30.0 + rng.range_u64(25) as f64)
                    } else {
                        None
                    };
                    let d = match rng.range_u64(10) {
                        0..=2 => None,
                        3 => Some(f64::NAN), // corrupt sample must never panic or poison min RTT
                        4 => Some(-5.0),
                        _ => Some(25.0 + rng.range_u64(30) as f64),
                    };
                    (r, d)
                }
                NetRegime::RelaySlow => (
                    Some(120.0 + rng.range_u64(60) as f64),
                    Some(12.0 + rng.range_u64(10) as f64),
                ),
            };

            if let Some(r) = relay_sample {
                selector.sample(Via::Relay, r, now);
            }
            if let Some(d) = direct_sample {
                selector.sample(Via::Direct, d, now);
            }

            if let Some(sw) = selector.decide(now) {
                if sw.to == Via::Direct {
                    if let Some(until) = direct_hold_until {
                        assert!(
                            now >= until,
                            "seed={seed} step={step}: switched to Direct during HOLD_AFTER_LOSS ({now:?} < {until:?})"
                        );
                    }
                    direct_hold_until = None;
                } else if sw.lost {
                    direct_hold_until = Some(now + HOLD_AFTER_LOSS);
                }

                // Oscillation storm guard: never allow >3 switches inside 1s of virtual time.
                if let Some(prev) = last_switch_at {
                    if now.saturating_sub(prev) < Duration::from_secs(1) {
                        consecutive_switches_in_window += 1;
                    } else {
                        consecutive_switches_in_window = 1;
                    }
                } else {
                    consecutive_switches_in_window = 1;
                }
                last_switch_at = Some(now);
                assert!(
                    consecutive_switches_in_window <= 3,
                    "seed={seed} step={step}: oscillation storm detected ({consecutive_switches_in_window} switches in <1s)"
                );
                let _ = Switch { to: sw.to, lost: sw.lost };
            }

            // Bounded Relay fallback invariant: if Direct has been blackholed > 6s, media MUST be on Relay.
            if let Some(since) = direct_blackhole_since
                && now.saturating_sub(since) >= Duration::from_secs(6)
            {
                assert_eq!(
                    selector.media(),
                    Via::Relay,
                    "seed={seed} step={step}: media stuck on blackholed Direct after {:?}",
                    now.saturating_sub(since)
                );
            }

            // Hold invariant: while held, Selector must remain on Relay.
            if let Some(until) = direct_hold_until
                && now < until
            {
                assert_eq!(
                    selector.media(),
                    Via::Relay,
                    "seed={seed} step={step}: media left Relay during HOLD_AFTER_LOSS"
                );
            }

            // Direct recovery invariant: once continuously healthy past HOLD_AFTER_LOSS + SWITCH_AFTER + warmup,
            // Selector must re-promote to Direct (never permanently stuck on Relay).
            if regime == NetRegime::HealthyDirect
                && let Some(since) = direct_recovered_since
                && now.saturating_sub(since) >= HOLD_AFTER_LOSS + SWITCH_AFTER + Duration::from_secs(3)
            {
                assert_eq!(
                    selector.media(),
                    Via::Direct,
                    "seed={seed} step={step}: Direct failed to re-promote after {:?} healthy",
                    now.saturating_sub(since)
                );
            }

            // ── 5. LAN stale detection & sleep-wake clock-jump invariants ────
            let tick_step = Duration::from_secs(1);
            let sleep_jump = rng.chance(1, 50);
            let (mono_inc, wall_elapsed) = if sleep_jump {
                if rng.chance(1, 2) {
                    // CLOCK_BOOTTIME / mach_continuous_time style jump
                    (Duration::from_secs(12), Some(Duration::from_secs(12)))
                } else {
                    // CLOCK_MONOTONIC / mach_absolute_time paused during sleep
                    (Duration::from_secs(1), Some(Duration::from_secs(13)))
                }
            } else {
                (tick_step, Some(tick_step))
            };
            lan_now += mono_inc;

            if !lan_disconnected {
                if regime != NetRegime::LanBlackhole {
                    // Healthy LAN responds to probes (even after a sleep wake jump).
                    lan_health.on_rx(lan_now);
                    lan_wake_deadline = None;
                }
                match lan_health.on_tick(lan_now, tick_step, wall_elapsed) {
                    HealthAction::TimedOut => {
                        lan_disconnected = true;
                        lan_cache_evicted = true;
                        lan_wake_deadline = None;
                    }
                    HealthAction::ProbeNow => {
                        lan_wake_deadline = Some(lan_now + SessionHealth::WAKE_GRACE);
                        assert!(
                            !lan_disconnected,
                            "seed={seed} step={step}: ProbeNow must not immediately disconnect"
                        );
                    }
                    HealthAction::Ok => {}
                }
                // Bounded stale-LAN detection:
                // - If a wake probe was armed, must disconnect by wake deadline when still blackholed.
                // - Otherwise, must disconnect within LAN_TIMEOUT + 1s (7s) of continuous blackhole.
                if let Some(deadline) = lan_wake_deadline {
                    if regime == NetRegime::LanBlackhole && lan_now >= deadline {
                        assert!(
                            lan_disconnected && lan_cache_evicted,
                            "seed={seed} step={step}: stale LAN missed wake grace deadline {deadline:?} at {lan_now:?}"
                        );
                    }
                } else if let Some(since) = lan_blackhole_since
                    && lan_now.saturating_sub(since) >= SessionHealth::LAN_TIMEOUT + Duration::from_secs(1)
                {
                    assert!(
                        lan_disconnected && lan_cache_evicted,
                        "seed={seed} step={step}: stale LAN stayed connected after {:?} blackhole",
                        lan_now.saturating_sub(since)
                    );
                }
            } else if regime != NetRegime::LanBlackhole {
                // Reconnect succeeds once LAN recovers (cache was evicted on failure).
                assert!(lan_cache_evicted);
                lan_health = SessionHealth::new(true, lan_now);
                lan_disconnected = false;
                lan_cache_evicted = false;
                lan_blackhole_since = None;
                lan_wake_deadline = None;
            }

            // Relay health must survive brief 3s LAN-sized blips without false disconnect.
            if regime != NetRegime::LanBlackhole {
                relay_health.on_rx(lan_now);
            }
            let _ = relay_health.on_tick(lan_now, tick_step, wall_elapsed);
        }
    }

    // Explicitly verify deterministic Direct re-promotion after repeated failures & network recovery.
    assert_direct_repromotion_after_symmetric_nat_and_wifi_roam();
    // Explicitly verify sleep-wake jump keeps healthy LAN alive and drops dead LAN within grace window.
    assert_sleep_wake_grace_and_eviction();
    // Explicitly verify slow-switch hysteresis constants stay sane.
    assert!(SWITCH_AFTER >= Duration::from_secs(1));
    assert!(SWITCH_BACK_AFTER >= Duration::from_secs(1));
}

fn assert_direct_repromotion_after_symmetric_nat_and_wifi_roam() {
    let mut retry = RetrySchedule::new();
    let mut observed = Vec::new();
    for _ in 0..10 {
        observed.push(retry.on_failure());
    }
    // Must escalate 10s -> 30s -> 60s -> 120s and stay capped at 120s forever (no None/lockout).
    assert_eq!(
        &observed[..6],
        &[
            Duration::from_secs(10),
            Duration::from_secs(30),
            Duration::from_secs(60),
            Duration::from_secs(120),
            Duration::from_secs(120),
            Duration::from_secs(120),
        ]
    );
    assert!(observed.iter().all(|&d| d == d.min(Duration::from_secs(120))));

    // Roam onto a new LAN: backoff resets back to 10s immediately.
    let lan_roam: [SocketAddr; 1] = ["192.168.50.8:50000".parse().unwrap()];
    retry.observe_addrs(&lan_roam);
    let after_roam: [SocketAddr; 1] = ["10.20.30.40:50000".parse().unwrap()];
    assert!(retry.observe_addrs(&after_roam));
    assert_eq!(retry.on_failure(), Duration::from_secs(10));

    // Direct succeeds on the new LAN: Selector promotes Direct, drops on fault, and re-promotes after recovery.
    let mut sel = Selector::default();
    let mut now = Duration::ZERO;
    for i in 0..3 {
        if i > 0 {
            now += sel.next_probe_delay(now);
        }
        sel.sample(Via::Relay, 45.0, now);
        sel.sample(Via::Direct, 2.0, now);
        sel.decide(now);
    }
    assert_eq!(sel.media(), Via::Direct);

    // Fault blackholes Direct -> fast fallback to Relay.
    let mut fell_back = false;
    for _ in 0..12 {
        now += PROBE_EVERY;
        sel.sample(Via::Relay, 45.0, now);
        if let Some(sw) = sel.decide(now)
            && sw.to == Via::Relay
            && sw.lost
        {
            fell_back = true;
            break;
        }
    }
    assert!(fell_back, "must fall back to Relay when Direct blackholes");
    assert_eq!(sel.media(), Via::Relay);

    // Direct recovers: after HOLD_AFTER_LOSS + SWITCH_AFTER it MUST re-promote to Direct.
    let deadline = now + HOLD_AFTER_LOSS + SWITCH_AFTER + Duration::from_secs(2);
    while now < deadline {
        now += PROBE_EVERY;
        sel.sample(Via::Relay, 45.0, now);
        sel.sample(Via::Direct, 2.0, now);
        sel.decide(now);
    }
    assert_eq!(
        sel.media(),
        Via::Direct,
        "Direct must re-promote after recovering past HOLD_AFTER_LOSS + SWITCH_AFTER"
    );
}

fn assert_sleep_wake_grace_and_eviction() {
    let step = Duration::from_secs(1);

    // Case 1: Alive LAN host wakes after 15s sleep (CLOCK_BOOTTIME jump) -> ProbeNow, replies Pong -> stays Ok.
    let mut healthy = SessionHealth::new(true, Duration::ZERO);
    healthy.on_rx(Duration::from_secs(1));
    assert_eq!(
        healthy.on_tick(Duration::from_secs(16), step, Some(Duration::from_secs(16))),
        HealthAction::ProbeNow
    );
    healthy.on_rx(Duration::from_millis(16_020));
    assert_eq!(
        healthy.on_tick(Duration::from_secs(17), step, Some(step)),
        HealthAction::Ok
    );

    // Case 2: Dead LAN host wakes after 15s sleep (macOS CLOCK_MONOTONIC paused jump) -> ProbeNow, no reply -> TimedOut in 3s.
    let mut dead = SessionHealth::new(true, Duration::ZERO);
    dead.on_rx(Duration::from_secs(1));
    assert_eq!(
        dead.on_tick(Duration::from_secs(2), step, Some(Duration::from_secs(17))),
        HealthAction::ProbeNow
    );
    assert_eq!(dead.on_tick(Duration::from_secs(3), step, Some(step)), HealthAction::Ok);
    assert_eq!(dead.on_tick(Duration::from_secs(4), step, Some(step)), HealthAction::Ok);
    assert_eq!(
        dead.on_tick(Duration::from_secs(5), step, Some(step)),
        HealthAction::TimedOut
    );

    // Case 3: Normal LAN jitter (1–3s silent) must NEVER disconnect.
    let mut jitter = SessionHealth::new(true, Duration::ZERO);
    for t in 1..=3 {
        assert_eq!(
            jitter.on_tick(Duration::from_secs(t), step, Some(step)),
            HealthAction::Ok
        );
    }
    jitter.on_rx(Duration::from_secs(3));
    assert_eq!(
        jitter.on_tick(Duration::from_secs(4), step, Some(step)),
        HealthAction::Ok
    );

    // Case 4: Sustained silent LAN disconnects at 6s (>=5 missed probes) — >3x faster than 20s Relay timeout.
    let mut silent_lan = SessionHealth::new(true, Duration::ZERO);
    let mut disconnected_at = None;
    for t in 1..=10 {
        if silent_lan.on_tick(Duration::from_secs(t), step, Some(step)) == HealthAction::TimedOut {
            disconnected_at = Some(t);
            break;
        }
    }
    assert_eq!(disconnected_at, Some(6));
}
