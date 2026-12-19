//! Repeat fixed or seeded three-node workloads without restarting the process.
use super::{NetworkState, SyncShared};
use anyhow::{Context, Result, ensure};
use std::{
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};

#[derive(Clone, Default)]
pub(super) struct Probes(Arc<Mutex<Vec<Node>>>);

struct Node {
    id: u8,
    sync: Weak<SyncShared>,
    network: Weak<NetworkState>,
}

impl Probes {
    pub(super) fn watch(&self, id: u8, sync: &Arc<SyncShared>, network: &Arc<NetworkState>) {
        self.0.lock().unwrap().push(Node {
            id,
            sync: Arc::downgrade(sync),
            network: Arc::downgrade(network),
        });
    }

    fn check_released(&self) -> Result<()> {
        let mut nodes = std::mem::take(&mut *self.0.lock().unwrap());
        nodes.sort_unstable_by_key(|node| node.id);
        ensure!(
            nodes.iter().map(|node| node.id).eq([1, 2, 3]),
            "expected one probe per node"
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        for node in nodes {
            while node.sync.strong_count() > 0 || node.network.strong_count() > 0 {
                ensure!(
                    Instant::now() < deadline,
                    "node {} retained after teardown: SyncShared={} NetworkState={}",
                    node.id,
                    node.sync.strong_count(),
                    node.network.strong_count()
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Sample {
    threads: u64,
    rss_kib: u64,
}

impl Sample {
    fn median(samples: [Self; 3]) -> Self {
        let mut threads = samples.map(|value| value.threads);
        let mut rss = samples.map(|value| value.rss_kib);
        threads.sort_unstable();
        rss.sort_unstable();
        Self {
            threads: threads[1],
            rss_kib: rss[1],
        }
    }

    // These are regression budgets for the fixed workload. RSS includes
    // allocator caches, so compare settled windows rather than peaks.
    fn check_growth(self, baseline: Self) -> Result<()> {
        ensure!(
            self.threads.saturating_sub(baseline.threads) <= 2,
            "thread count grew by more than 2: {baseline:?} -> {self:?}"
        );
        ensure!(
            self.rss_kib.saturating_sub(baseline.rss_kib) <= 64 * 1024,
            "RSS grew by more than 64 MiB: {baseline:?} -> {self:?}"
        );
        Ok(())
    }
}

#[cfg(target_os = "macos")]
fn sample() -> Result<Sample> {
    let pid = std::process::id().to_string();
    let ps = |args: &[&str]| -> Result<String> {
        let output = std::process::Command::new("/bin/ps").args(args).output()?;
        ensure!(
            output.status.success(),
            "ps failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?)
    };
    let threads = ps(&["-M", "-p", &pid])?.lines().skip(1).count() as u64;
    let rss_kib = ps(&["-p", &pid, "-o", "rss="])?.trim().parse()?;
    Ok(Sample { threads, rss_kib })
}

#[cfg(target_os = "linux")]
fn sample() -> Result<Sample> {
    linux_sample(&std::fs::read_to_string("/proc/self/status")?)
}

#[cfg(any(target_os = "linux", test))]
fn linux_sample(status: &str) -> Result<Sample> {
    let field = |key: &str| -> Result<u64> {
        status
            .lines()
            .find_map(|line| line.strip_prefix(key))
            .and_then(|value| value.split_whitespace().next())
            .with_context(|| format!("missing {key} in /proc/self/status"))?
            .parse()
            .with_context(|| format!("invalid {key}"))
    };
    Ok(Sample {
        threads: field("Threads:")?,
        rss_kib: field("VmRSS:")?,
    })
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn sample() -> Result<Sample> {
    anyhow::bail!("resource sampling requires Linux or macOS")
}

pub(super) fn run(rounds: usize, seed: u64, mixed: bool) -> Result<()> {
    ensure!(rounds >= 6, "soak requires at least 6 rounds");
    ensure!(
        std::env::var_os("CKB_DST_PROTOCOL_TRACE").is_none(),
        "soak would overwrite the protocol trace"
    );
    let probes = Probes::default();
    let mut window = [Sample::default(); 3];
    let mut baseline = None;
    for round in 1..=rounds {
        let (round_seed, height, fault) = if mixed {
            (
                seed.wrapping_add((round - 1) as u64),
                19,
                super::churn::MIXED,
            )
        } else {
            (seed, 12, "multi-peer-churn")
        };
        super::run_scenario(
            round_seed,
            height,
            fault.into(),
            "relay".into(),
            Some(probes.clone()),
        )
        .with_context(|| format!("round {round} seed={round_seed} fault={fault}"))?;
        std::thread::sleep(Duration::from_millis(200));
        probes
            .check_released()
            .with_context(|| format!("round {round} seed={round_seed} fault={fault}"))?;
        let sample = sample()?;
        ensure!(
            sample.threads > 0 && sample.rss_kib > 0,
            "invalid sample: {sample:?}"
        );
        window.rotate_left(1);
        window[2] = sample;
        eprintln!(
            "round={round} threads={} rss_kib={}",
            sample.threads, sample.rss_kib
        );
        if round == 3 {
            baseline = Some(Sample::median(window));
        } else if round >= 6 {
            Sample::median(window)
                .check_growth(baseline.unwrap())
                .with_context(|| format!("soak seed={seed} round={round}"))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_sustained_growth_and_tolerates_one_outlier() {
        let base = Sample {
            threads: 20,
            rss_kib: 340_000,
        };
        let limit = Sample {
            threads: 22,
            rss_kib: 340_000 + 64 * 1024,
        };
        let threads = Sample {
            threads: 23,
            ..base
        };
        let memory = Sample {
            rss_kib: limit.rss_kib + 1,
            ..base
        };
        limit.check_growth(base).unwrap();
        for spike in [threads, memory] {
            Sample::median([base, spike, base])
                .check_growth(base)
                .unwrap();
            assert!(
                Sample::median([spike, base, spike])
                    .check_growth(base)
                    .is_err()
            );
        }
    }

    #[test]
    fn reads_current_linux_resources_not_peak_usage() {
        let value = linux_sample("VmHWM: 5000 kB\nVmRSS:\t 4136 kB\nThreads:\t20\n").unwrap();
        assert_eq!((value.threads, value.rss_kib), (20, 4136));
        assert!(linux_sample("Threads: 1").is_err());
    }
}
