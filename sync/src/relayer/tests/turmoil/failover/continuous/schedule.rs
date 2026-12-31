//! Versioned protocol inputs, independent of the RNG used to generate them.
use super::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::relayer::tests::turmoil) struct Schedule {
    version: u8,
    pub(super) rounds: Vec<Action>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Action {
    pub(super) primary: usize,
    pub(super) failover: bool,
    pub(super) reverse: bool,
    pub(super) duplicate: bool,
    pub(super) delay_ms: u64,
    pub(super) downstream: Vec<Delivery>,
    pub(super) switch_source: bool,
    pub(super) fork: bool,
}

impl Action {
    fn clear_noise(&mut self) {
        self.delay_ms = 0;
        self.duplicate = false;
        self.reverse = false;
        for delivery in &mut self.downstream {
            if let Delivery::Deliver {
                delay_ms,
                duplicate,
            } = delivery
            {
                *delay_ms = 0;
                *duplicate = false;
            }
        }
    }

    fn clear_loss(&mut self) {
        if !self.fork {
            for delivery in &mut self.downstream {
                if !matches!(delivery, Delivery::Deliver { .. }) {
                    *delivery = Delivery::Deliver {
                        delay_ms: 0,
                        duplicate: false,
                    };
                }
            }
        }
    }
}

impl Schedule {
    pub(in crate::relayer::tests::turmoil) fn resolve(
        saved: Option<Self>,
        seed: u64,
        rounds: usize,
        nodes: usize,
        fork: bool,
    ) -> Self {
        assert!((3..=10).contains(&nodes));
        assert!((1..=16).contains(&rounds));
        let leaves = nodes - 3;
        let schedule = saved.unwrap_or_else(|| {
            let mut rng = StdRng::seed_from_u64(seed);
            let mut faults = StdRng::seed_from_u64(seed ^ u64::from_le_bytes(*b"relayhop"));
            Self {
                version: 1,
                rounds: (0..2 * rounds)
                    .map(|index| Action {
                        primary: rng.gen_range(0..2),
                        failover: rng.gen_bool(0.5),
                        reverse: rng.gen_bool(0.5),
                        duplicate: rng.gen_bool(0.5),
                        delay_ms: rng.gen_range(5..=200),
                        downstream: fanout::plan(&mut faults, leaves, index % rounds, rounds),
                        switch_source: leaves >= 2 && index % 2 == 1,
                        fork: fork && index % rounds == 2,
                    })
                    .collect(),
            }
        });
        assert_eq!(schedule.version, 1, "unsupported schedule version");
        assert_eq!(schedule.rounds.len(), 2 * rounds);
        for (i, a) in schedule.rounds.iter().enumerate() {
            assert!(a.primary < 2 && a.delay_ms <= 200);
            assert_eq!(a.downstream.len(), leaves);
            assert!(!a.switch_source || leaves >= 2);
            assert_eq!(a.fork, fork && i % rounds == 2);
            assert!(
                a.downstream
                    .iter()
                    .filter(|d| !matches!(d, Delivery::Deliver { .. }))
                    .count()
                    <= 1
            );
            for d in &a.downstream {
                if let Delivery::Deliver { delay_ms, .. } = d {
                    assert!(*delay_ms <= 100);
                }
            }
        }
        schedule
    }

    pub(in crate::relayer::tests::turmoil) fn without_fork_and_leaves(&self) -> Self {
        let mut reduced = self.clone();
        for action in &mut reduced.rounds {
            action.downstream.clear();
            action.fork = false;
            action.switch_source = false;
        }
        reduced
    }

    // Remove independent classes of faults first, then try individual rounds.
    // A fork checkpoint always includes a reconnect and must keep that stimulus.
    pub(in crate::relayer::tests::turmoil) fn simpler(&self) -> Vec<Self> {
        let mut variants = Vec::new();
        let mut try_edit = |edit: fn(&mut Action)| {
            let mut plan = self.clone();
            for action in &mut plan.rounds {
                edit(action);
            }
            if plan != *self {
                variants.push(plan);
            }
        };
        try_edit(Action::clear_noise);
        try_edit(|a| a.failover = false);
        try_edit(|a| a.switch_source = false);
        try_edit(Action::clear_loss);
        for i in 0..self.rounds.len() {
            let mut plan = self.clone();
            let action = &mut plan.rounds[i];
            action.clear_noise();
            action.clear_loss();
            action.failover = false;
            action.switch_source = false;
            if plan != *self && !variants.contains(&plan) {
                variants.push(plan);
            }
        }
        variants
    }

    pub(in crate::relayer::tests::turmoil) fn shortened(&self, n: usize) -> Self {
        let mut result = self.clone();
        let half = result.rounds.len() / 2;
        result.rounds.truncate(half + n);
        result.rounds.drain(n..half);
        result
    }
}

#[test]
fn recorded_actions_override_generator_and_keep_stage_prefixes() {
    let original = Schedule::resolve(None, 7, 4, 6, false);
    let encoded = serde_json::to_vec(&original).unwrap();
    let saved = serde_json::from_slice(&encoded).unwrap();
    let replay = Schedule::resolve(Some(saved), 19, 4, 6, false);
    assert_eq!(replay, original);
    assert_ne!(replay, Schedule::resolve(None, 19, 4, 6, false));
    let reduced = replay.shortened(1);
    assert_eq!(
        reduced.rounds,
        [original.rounds[0].clone(), original.rounds[4].clone()]
    );
}

#[test]
#[should_panic(expected = "unsupported schedule version")]
fn rejects_unknown_schedule_version() {
    let mut plan = Schedule::resolve(None, 7, 1, 3, false);
    plan.version = 2;
    Schedule::resolve(Some(plan), 7, 1, 3, false);
}
