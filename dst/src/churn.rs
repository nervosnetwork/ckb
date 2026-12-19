use rand::{SeedableRng, rngs::StdRng, seq::SliceRandom};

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
