use rand::{Rng, SeedableRng, rngs::StdRng, seq::SliceRandom};

pub const SEEDED: &str = "multi-peer-seeded-churn";

// Keep the original alternating case stable. Draw the entire order before
// the first disconnect, independently of Turmoil and protocol RNG calls.
pub fn order<T: Copy>(seed: Option<u64>, primary: T, backup: T) -> [T; 4] {
    let mut roles = [primary, backup, primary, backup];
    if let Some(seed) = seed {
        let mut rng = StdRng::seed_from_u64(seed ^ u64::from_le_bytes(*b"ckbchurn"));
        roles.shuffle(&mut rng);
    }
    roles
}

pub const MIXED: &str = "multi-peer-mixed";

pub const FIXED: &str = "multi-peer-churn";
pub const LONG: &str = "multi-peer-long-churn";

pub fn mixed_mask(fault: &str) -> Option<u8> {
    parse_mask(fault, MIXED)
}

// Each retained bit keeps the same action and delay when reducing a case.
fn parse_mask(fault: &str, base: &str) -> Option<u8> {
    if fault == base {
        return Some(15);
    }
    let suffix = fault.strip_prefix(base)?.strip_prefix('-')?;
    let value: u8 = suffix.parse().ok()?;
    (value < 16 && value.to_string() == suffix).then_some(value)
}

// Keep this choice independent of the mask so reduction never moves a fault.
pub fn replacement_height(seed: u64, mask: u8) -> Option<u64> {
    let mut rng = StdRng::seed_from_u64(seed ^ u64::from_le_bytes(*b"ckbphase"));
    (mask & 8 != 0).then(|| if rng.gen_bool(0.5) { 13 } else { 16 })
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Plan {
    pub base: &'static str,
    pub mask: u8,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Replacement {
    pub group: u8,
    pub primary: bool,
    pub hold_ms: u64,
}

impl Plan {
    pub fn parse(fault: &str) -> Option<Self> {
        [FIXED, SEEDED, LONG]
            .into_iter()
            .find_map(|base| parse_mask(fault, base).map(|mask| Self { base, mask }))
    }

    pub fn events(self, seed: u64) -> Vec<Replacement> {
        if self.base != LONG {
            return order((self.base == SEEDED).then_some(seed), true, false)
                .into_iter()
                .enumerate()
                .filter(|(i, _)| self.mask & (1 << i) != 0)
                .map(|(i, primary)| Replacement {
                    group: i as u8,
                    primary,
                    hold_ms: 0,
                })
                .collect();
        }
        // Generate every batch before filtering. Removing an earlier batch
        // must not change a later batch's peers or delays.
        let mut rng = StdRng::seed_from_u64(seed ^ u64::from_le_bytes(*b"ckblong!"));
        let mut events = Vec::new();
        for group in 0..4 {
            let mut peers = [true, false, true, false, true, false, true, false];
            peers.shuffle(&mut rng);
            for primary in peers {
                let hold_ms = rng.gen_range(100..=1500);
                if self.mask & (1 << group) != 0 {
                    events.push(Replacement {
                        group,
                        primary,
                        hold_ms,
                    });
                }
            }
        }
        events
    }
}
