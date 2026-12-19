use std::collections::HashSet;
use std::time::Duration;

pub(super) type Key = (i32, u32, u32);

pub(super) struct Rebuild {
    old: Key,
    pub(super) keep: HashSet<Key>,
}

impl Rebuild {
    pub(super) fn capture(old: Key, active: impl Iterator<Item = Key>) -> Option<Self> {
        let keep: HashSet<_> = active.filter(|&k| k != old).collect();
        (!keep.is_empty()).then_some(Self { old, keep })
    }

    pub(super) fn detached(&self, active: &HashSet<Key>, available: &HashSet<Key>) -> bool {
        newly_available(self.old, available, active)
    }
}

pub(super) fn newly_available(key: Key, available: &HashSet<Key>, active: &HashSet<Key>) -> bool {
    !available.contains(&key) && !active.contains(&key)
}

pub(super) fn independent(
    paths: impl Iterator<Item = (Key, Key)> + Clone,
    target: Key,
    baseline: Option<&HashSet<Key>>,
) -> bool {
    let Some((_, source)) = paths.clone().find(|&(t, _)| t == target) else {
        return false;
    };
    let mut others = paths.filter(|&(t, _)| t != target);
    if others.clone().any(|(_, s)| s == source) {
        return false;
    }
    baseline.is_none_or(|expected| {
        others.clone().count() == expected.len() && others.all(|(t, _)| expected.contains(&t))
    })
}

#[derive(Default)]
pub(super) struct Settling {
    since: Option<(Duration, (u8, u32, u32))>,
}

impl Settling {
    pub(super) fn observe(&mut self, now: Duration, sample: Option<(u8, u32, u32)>) -> bool {
        if let (Some((start, previous)), Some(current)) = (self.since, sample)
            && previous == current
        {
            return now.saturating_sub(start) >= Duration::from_millis(400);
        }
        self.since = sample.map(|value| (now, value));
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_independent_target_with_original_screens_is_ready() {
        let external = (0, 1, 2);
        let internal = (0, 1, 1);
        let ipad = (0, 2, 1);
        let baseline = HashSet::from([external]);
        let valid =
            |paths: &[(Key, Key)]| independent(paths.iter().copied(), ipad, Some(&baseline));
        assert!(valid(&[(external, external), (ipad, ipad)]));
        assert!(!valid(&[(external, external), (ipad, external)]));
        assert!(!valid(&[(internal, internal), (ipad, ipad)]));
        assert!(!valid(&[
            (external, external),
            (internal, internal),
            (ipad, ipad)
        ]));
        assert!(!valid(&[(external, external)]));
        assert!(independent(
            [(ipad, ipad)].into_iter(),
            ipad,
            Some(&HashSet::new())
        ));
        assert!(independent(
            [(external, external), (internal, internal), (ipad, ipad)].into_iter(),
            ipad,
            Some(&HashSet::from([external, internal]))
        ));
    }

    #[test]
    fn rebuild_waits_for_detach_and_never_adopts_a_woken_panel() {
        let old = (0, 2, 1);
        let external = (0, 1, 2);
        let internal = (0, 1, 1);
        let request = Rebuild::capture(old, [external, old].into_iter()).unwrap();
        let changed = HashSet::from([external, internal]);
        assert!(!request.detached(&changed, &HashSet::from([old])));
        assert!(!request.detached(&HashSet::from([old, external]), &HashSet::new()));
        assert!(request.detached(&changed, &HashSet::new()));
        assert_eq!(request.keep, HashSet::from([external]));
        assert!(Rebuild::capture(old, [old].into_iter()).is_none());
    }

    #[test]
    fn reconnect_can_reuse_a_previously_unavailable_target() {
        let key = (0, 2, 1);
        assert!(newly_available(key, &HashSet::new(), &HashSet::new()));
        assert!(!newly_available(
            key,
            &HashSet::from([key]),
            &HashSet::new()
        ));
        assert!(!newly_available(
            key,
            &HashSet::new(),
            &HashSet::from([key])
        ));
    }

    #[test]
    fn hotplug_restarts_settling_after_clone_or_index_change() {
        for seed in 1..=64u32 {
            let mut rng = seed;
            let mut state = Settling::default();
            let mut history = Vec::new();
            for tick in 0..80 {
                rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
                let output = match rng >> 29 {
                    0 if tick < 70 => None,
                    1 if tick < 70 => Some((2, 1920, 1080)),
                    _ => Some((1, 1920, 1080)),
                };
                history.push(output);
                let ready = state.observe(Duration::from_millis(tick * 100), output);
                let expected = tick >= 4
                    && output.is_some()
                    && history.iter().rev().take(5).all(|v| *v == output);
                assert_eq!(ready, expected, "seed={seed} tick={tick}");
            }
        }
    }
}
