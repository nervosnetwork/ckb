//! Count only completed rounds. The partial download before restart has no verified marker.
#[path = "../../../sync/src/relayer/tests/turmoil/trace_case/milestones.rs"]
mod milestones;

use super::{guided::EXTRA_CASES, read, triage, write};
use anyhow::{Context, Result, ensure};
use clap::{Arg, ArgMatches, Command, value_parser};
use regex::Regex;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::LazyLock,
};

pub(super) fn command() -> Command {
    Command::new("report")
        .about("Summarize a campaign or compare chronological reports")
        .arg(
            Arg::new("root")
                .required_unless_present("trend")
                .conflicts_with("trend")
                .value_parser(value_parser!(PathBuf)),
        )
        .arg(
            Arg::new("trend")
                .long("trend")
                .num_args(2..)
                .value_parser(value_parser!(PathBuf)),
        )
        .arg(
            Arg::new("baseline")
                .long("baseline")
                .requires("trend")
                .value_parser(value_parser!(PathBuf)),
        )
}

pub(super) fn transitions(saved: &Value) -> Result<Vec<String>> {
    static CHECK: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^verified round=(\d+) owner=SessionId\((\d+)\) synced=3 delivered=\[([\d, ]*)\] sessions=\[([^]]+)\]").unwrap()
    });
    let mut previous = "start".to_owned();
    let mut sessions = None;
    let mut edges = Vec::new();
    let lines = saved["expected"]
        .as_str()
        .context("missing checkpoints")?
        .lines()
        .collect::<Vec<_>>();
    let seed = saved["case"]["seed"].as_u64().context("missing seed")?;
    ensure!(
        lines.first().copied() == Some(format!("seed={seed} continuous").as_str()),
        "wrong journal seed"
    );
    let interrupted = match saved["case"]["scenario"].as_str() {
        Some("interrupted") => true,
        Some("continuous") => false,
        _ => anyhow::bail!("unexpected campaign scenario"),
    };
    let pairs = milestones::verified_rounds(&lines, 4, interrupted).map_err(anyhow::Error::msg)?;
    let durations: [u64; 2] = saved["case"]
        .get("partition_secs")
        .map(|v| serde_json::from_value(v.clone()))
        .transpose()?
        .unwrap_or_default();
    if interrupted && saved["case"]["fork"] == true {
        milestones::check_forks(&lines, 4, durations).map_err(anyhow::Error::msg)?;
    } else {
        ensure!(
            durations == [0, 0] && !lines.iter().any(|line| line.contains(" replaced=")),
            "unexpected partition or fork"
        );
    }
    for (index, (start, line)) in pairs.into_iter().enumerate() {
        if index == 4 {
            previous = "restart".into();
            sessions = None;
        }
        let reverse = start
            .split_whitespace()
            .find_map(|s| s.strip_prefix("reverse="))
            .context("missing journal block order")?
            .parse::<bool>()?;
        ensure!(
            saved["case"]["schedule"]["rounds"][index]["reverse"] == reverse,
            "block order differs from journal in round {index}"
        );
        let parts = CHECK.captures(line).context("invalid checkpoint")?;
        let owner = if parts[2].parse::<usize>()? % 2 == 0 {
            "primary"
        } else {
            "backup"
        };
        let next = parts.get(4).unwrap().as_str();
        let delivery = if sessions.replace(next).is_some_and(|old| old != next) {
            "reconnected"
        } else if &parts[3] == "0, 1, 2" {
            "full"
        } else {
            "loss"
        };
        let chain = if !line.contains(" replaced=") {
            "extend"
        } else if durations[index / 4] == 0 {
            "fork"
        } else {
            "partitioned-fork"
        };
        let state = format!("{owner}/{delivery}/{chain}");
        edges.push(format!("{previous} -> {state}"));
        previous = state;
    }
    Ok(edges)
}

type Counts = BTreeMap<String, u64>;

// The interrupted worker omits default values when serializing its resolved case.
fn normalized(mut case: Value) -> Value {
    if case["scenario"] == "interrupted" {
        let fields = case.as_object_mut().unwrap();
        if fields.get("partition_secs") == Some(&json!([0, 0])) {
            fields.remove("partition_secs");
        }
        if fields.get("fork") == Some(&Value::Bool(false)) {
            fields.remove("fork");
        }
    }
    case
}

pub(super) fn summarize(root: &Path) -> Result<Value> {
    // A failed rebuild must not leave a successful report for --trend.
    let output = root.join("report.json");
    if let Err(err) = std::fs::remove_file(&output)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        return Err(err).with_context(|| format!("invalidate {}", output.display()));
    }
    let mut groups = BTreeMap::<String, Vec<PathBuf>>::new();
    let mut incomplete = BTreeSet::new();
    let mut plans = BTreeMap::new();
    let mut campaigns = BTreeMap::<PathBuf, usize>::new();
    let mut edges = Counts::new();
    let mut checks = Counts::new();
    let mut recordings = 0;
    // Discover manifests first. Numbered folders sort before campaign.json.
    let mut cases = BTreeSet::new();
    for entry in walkdir::WalkDir::new(root).sort_by_file_name() {
        let entry = entry?;
        if entry.file_name() == "campaign.json" {
            ensure!(
                entry.file_type().is_file(),
                "expected a regular campaign manifest in {}",
                entry.path().display()
            );
            let count = read(entry.path())?["count"]
                .as_u64()
                .filter(|n| (1..=100).contains(n))
                .context("invalid campaign step count")?;
            let parent = entry.path().parent().unwrap().strip_prefix(root)?;
            plans.insert(parent.to_owned(), count as usize);
            continue;
        }
        if entry.file_name() != "case.json" || !entry.file_type().is_file() {
            continue;
        }
        let folder = entry.path().parent().unwrap();
        if folder
            .file_name()
            .is_some_and(|s| s.to_string_lossy().starts_with("p2p-trace-"))
        {
            continue;
        }
        cases.insert(folder.to_owned());
    }
    // Test membership in the walk, not Path::is_file(), which follows symlinks.
    for parent in plans.keys() {
        for scenario in EXTRA_CASES {
            let label = parent.join(scenario);
            if !cases.contains(&root.join(&label)) {
                incomplete.insert(label);
            }
        }
    }
    for folder in &cases {
        let relative = folder.strip_prefix(root)?;
        let parent = relative.parent().unwrap_or(Path::new(""));
        // A manifest owns its whole subtree. Only sibling legacy campaigns
        // can infer their step count from the directory names.
        ensure!(
            !parent.ancestors().skip(1).any(|p| plans.contains_key(p)),
            "nested case inside a planned campaign: {}",
            relative.display()
        );
        let planned = plans.get(parent);
        let input = read(folder.join("case.json"))?;
        if let Some(name) = relative.file_name().and_then(|n| n.to_str())
            && name.len() == 3
            && name.bytes().all(|b| b.is_ascii_digit())
        {
            let index = name.parse::<usize>()?;
            if let Some(count) = planned {
                ensure!(
                    index < *count,
                    "step {} exceeds planned count {count}",
                    relative.display()
                );
                ensure!(
                    matches!(
                        input["scenario"].as_str(),
                        Some("continuous" | "interrupted")
                    ),
                    "unexpected numbered scenario in {}",
                    folder.display()
                );
            } else {
                // Older campaigns have no manifest. The largest index still exposes gaps.
                let count = campaigns.entry(parent.to_owned()).or_default();
                *count = (*count).max(index + 1);
            }
        } else if planned.is_some() {
            ensure!(
                input["scenario"]
                    .as_str()
                    .is_some_and(|s| EXTRA_CASES.contains(&s) && relative.ends_with(s)),
                "unexpected campaign case in {}",
                folder.display()
            );
        }
        let label = if relative.as_os_str().is_empty() {
            Path::new(".")
        } else {
            relative
        };
        if let Some(group) = triage::classify(folder)? {
            groups.entry(group).or_default().push(label.to_owned());
        }
        let file = folder.join("recording.json");
        if !file.exists() {
            incomplete.insert(label.to_owned());
            continue;
        }
        let saved = read(&file)?;
        ensure!(
            normalized(input) == normalized(saved["case"].clone()),
            "recording input differs from case.json in {}",
            folder.display()
        );
        let journal = saved["expected"]
            .as_str()
            .context("missing recording journal")?;
        recordings += 1;
        let mut add = |key: &str, count: u64| *checks.entry(key.into()).or_default() += count;
        match saved["case"]["scenario"].as_str() {
            Some("protocol-checks") => {
                let seed = saved["case"]["seed"].as_u64().context("missing seed")?;
                ensure!(
                    journal.trim_end()
                        == format!(
                            "seed={seed} protocol-checks\nibd reassigned\norphan stored\norphan connected\nduplicate rejected"
                        ),
                    "incomplete protocol checkpoints in {}",
                    file.display()
                );
                add("IBD: reassigned after disconnect", 1);
                add("orphan: stored and connected after parent", 1);
                add("tx pool: duplicate rejected", 1);
            }
            Some("late-backup") => {
                let seed = saved["case"]["seed"].as_u64().context("missing seed")?;
                ensure!(
                    journal.lines().next() == Some(format!("seed={seed} late-backup").as_str()),
                    "wrong late-backup journal seed in {}",
                    file.display()
                );
                let empty = journal
                    .split_once("stalled tip=0 empty=")
                    .and_then(|(_, s)| s.split_whitespace().next())
                    .context("missing late backup marker")?;
                ensure!(
                    journal.contains("recovered tip="),
                    "missing recovery marker"
                );
                add("GetHeaders: empty reply followed by retry", empty.parse()?);
                add("peer: replacement extended tip", 1);
            }
            _ => {
                let rounds = saved["case"]["schedule"]["rounds"]
                    .as_array()
                    .context("missing rounds")?;
                let verified = transitions(&saved)?;
                let recorded: Vec<String> = serde_json::from_value(
                    read(folder.join("coverage.json"))?["transitions"].take(),
                )?;
                // Older reports labeled zero-duration forks as partitioned.
                // Accept that exact legacy sequence, but count the corrected edges.
                ensure!(
                    rounds.len() == verified.len()
                        && (recorded == verified
                            || recorded.iter().cloned().eq(verified
                                .iter()
                                .map(|edge| edge.replace("/fork", "/partitioned-fork")))),
                    "coverage mismatch in {}",
                    file.display()
                );
                for (round, edge) in rounds.iter().zip(verified) {
                    let mut parts = edge.split_once(" -> ").unwrap().1.split('/');
                    let owner = parts.next().unwrap();
                    let order = if round["reverse"].as_bool().context("missing block order")? {
                        "descending"
                    } else {
                        "ascending"
                    };
                    add(
                        &format!("blocks: scheduled on {owner}, delivered {order}"),
                        1,
                    );
                    add("inflight: two blocks delivered and cleared", 1);
                    add("tx queue: requested to known and empty", 1);
                    if owner == "backup" {
                        add("peer: primary disconnected with two inflight blocks", 1);
                    }
                    if parts.next() == Some("reconnected") {
                        add("peer: downstream session replaced", 1);
                    }
                    *edges.entry(edge).or_default() += 1;
                }
                add(
                    "inflight: interrupted with two blocks",
                    journal.matches("interrupted round=").count() as u64,
                );
            }
        }
    }
    for (parent, count) in campaigns.into_iter().chain(plans) {
        for i in 0..count {
            let label = parent.join(format!("{i:03}"));
            if !cases.contains(&root.join(&label)) {
                incomplete.insert(label);
            }
        }
    }
    let result = json!({
        "recordings": recordings, "distinct_edges": edges.len(), "edges": edges,
        "verified": checks, "failure_groups": groups, "incomplete": incomplete,
    });
    let pending = tempfile::NamedTempFile::new_in(root)?;
    write(pending.path(), &result)?;
    pending.persist(output)?;
    Ok(result)
}

fn trend(paths: &[&PathBuf], baseline: Option<&PathBuf>) -> Result<Value> {
    let complete = |report: &Value| {
        report
            .get("incomplete")
            .is_none_or(|v| v.as_array().is_some_and(Vec::is_empty))
            && report
                .get("failure_groups")
                .is_none_or(|v| v.as_object().is_some_and(|g| g.is_empty()))
    };
    let mut history = Vec::new();
    let mut seen = BTreeSet::new();
    for path in paths {
        let mut report = read(path)?;
        let counts: Counts = serde_json::from_value(report["edges"].take())?;
        ensure!(
            !counts.is_empty() && report.get("failure_groups").is_some() && complete(&report),
            "expected a successful campaign in {}",
            path.display()
        );
        seen.extend(counts.keys().cloned());
        history.push(counts);
    }
    let mut reference = BTreeSet::new();
    if let Some(path) = baseline {
        let report = read(path)?;
        ensure!(
            complete(&report),
            "incomplete or failed baseline in {}",
            path.display()
        );
        reference.extend(
            report["edges"]
                .as_object()
                .context("missing baseline edges")?
                .keys()
                .cloned(),
        );
    }
    let last = history.last().context("empty history")?;
    let lost = seen
        .iter()
        .filter(|k| !last.contains_key(*k))
        .collect::<Vec<_>>();
    let never = reference.difference(&seen).collect::<Vec<_>>();
    let counts = reference
        .union(&seen)
        .map(|k| {
            (
                k,
                history
                    .iter()
                    .map(|c| c.get(k).copied().unwrap_or(0))
                    .collect::<Vec<_>>(),
            )
        })
        .collect::<BTreeMap<_, _>>();
    Ok(json!({"reports":paths,"never_seen":never,"lost":lost,"counts":counts}))
}

pub(super) fn run(args: &ArgMatches) -> Result<()> {
    let result = if let Some(paths) = args.get_many::<PathBuf>("trend") {
        trend(&paths.collect::<Vec<_>>(), args.get_one("baseline"))?
    } else {
        summarize(args.get_one::<PathBuf>("root").unwrap())?
    };
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn skipped_links_cannot_complete_a_campaign() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("campaign");
        std::fs::create_dir_all(root.join("000"))?;
        write(root.join("campaign.json"), &json!({"count":1}))?;
        let other = tmp.path().join("other");
        std::fs::create_dir(&other)?;
        let case = other.join("case.json");
        write(&case, &json!({}))?;
        std::os::unix::fs::symlink(&case, root.join("000/case.json"))?;
        std::os::unix::fs::symlink(&other, root.join("protocol-checks"))?;
        assert_eq!(
            summarize(&root)?["incomplete"],
            json!(["000", "late-backup", "protocol-checks"])
        );
        let manifest = root.join("campaign.json");
        let linked = other.join("campaign.json");
        std::fs::rename(&manifest, &linked)?;
        std::os::unix::fs::symlink(linked, manifest)?;
        assert!(summarize(&root).is_err());
        Ok(())
    }

    #[test]
    fn failed_rebuild_invalidates_previous_report_until_recovery() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let saved: Value = serde_json::from_str(include_str!(
            "../../../sync/src/relayer/tests/fixtures/traces/partitioned-forks.json"
        ))?;
        write(root.join("case.json"), &saved["case"])?;
        write(root.join("recording.json"), &saved)?;
        let coverage = root.join("coverage.json");
        let valid = json!({"transitions": transitions(&saved)?});
        write(&coverage, &valid)?;
        let path = root.join("report.json");
        summarize(root)?;
        trend(&[&path, &path], None)?;
        write(&coverage, &json!({"transitions":[]}))?;
        assert!(summarize(root).is_err());
        assert!(trend(&[&path, &path], None).is_err());
        write(&coverage, &valid)?;
        summarize(root)?;
        trend(&[&path, &path], None)?;
        Ok(())
    }

    #[test]
    fn reject_extra_steps_in_combined_report() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("campaign");
        let saved: Value = serde_json::from_str(include_str!(
            "../../../sync/src/relayer/tests/fixtures/traces/partitioned-forks.json"
        ))?;
        for step in ["000", "001"] {
            let dir = root.join(step);
            std::fs::create_dir_all(&dir)?;
            write(dir.join("case.json"), &saved["case"])?;
            write(dir.join("recording.json"), &saved)?;
            write(
                dir.join("coverage.json"),
                &json!({"transitions": transitions(&saved)?}),
            )?;
        }
        write(root.join("campaign.json"), &json!({"count": 1}))?;
        assert!(
            summarize(tmp.path())
                .unwrap_err()
                .to_string()
                .contains("exceeds planned count")
        );
        let backup = root.join("backup");
        std::fs::create_dir(&backup)?;
        std::fs::rename(root.join("001"), backup.join("000"))?;
        assert!(summarize(tmp.path()).is_err());
        std::fs::rename(&backup, tmp.path().join("legacy"))?;
        assert_eq!(summarize(tmp.path())?["recordings"], 2);
        Ok(())
    }

    #[test]
    fn check_partition_duration_on_both_sides_of_restart() -> Result<()> {
        let mut saved: Value = serde_json::from_str(include_str!(
            "../../../sync/src/relayer/tests/fixtures/traces/partition-before-restart.json"
        ))?;
        let journal = saved["expected"].as_str().unwrap().to_owned();
        saved["expected"] = json!(journal.replace("partition_secs=900", "partition_secs=600"));
        assert!(transitions(&saved).is_err());
        saved["expected"] = json!(journal);
        saved["case"]["partition_secs"][1] = json!(120);
        assert!(transitions(&saved).is_err());
        saved["case"]["partition_secs"][1] = json!(0);
        let edges = transitions(&saved)?;
        assert!(edges[2].ends_with("/partitioned-fork"));
        assert!(edges[6].ends_with("/fork"));
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        write(dir.join("case.json"), &saved["case"])?;
        write(dir.join("recording.json"), &saved)?;
        let mut legacy = edges.clone();
        for edge in &mut legacy[6..] {
            *edge = edge.replace("/fork", "/partitioned-fork");
        }
        write(dir.join("coverage.json"), &json!({"transitions":legacy}))?;
        assert_eq!(summarize(dir)?["edges"][&edges[6]], 1);
        legacy.pop();
        write(dir.join("coverage.json"), &json!({"transitions":legacy}))?;
        assert!(summarize(dir).is_err());
        Ok(())
    }

    #[test]
    fn reject_wrong_case_and_seed() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let saved: Value = serde_json::from_str(include_str!(
            "../../../sync/src/relayer/tests/fixtures/traces/protocol-checks.json"
        ))?;
        write(root.join("recording.json"), &saved)?;
        for input in [
            json!({"scenario":"late-backup","seed":7}),
            json!({"scenario":"protocol-checks","seed":8}),
        ] {
            write(root.join("case.json"), &input)?;
            assert!(summarize(root).is_err());
        }
        Ok(())
    }

    #[test]
    fn compare_explicit_schedule_and_omitted_defaults() {
        let case =
            json!({"scenario":"interrupted","seed":7,"schedule":{"rounds":[{"delay_ms":1}]}});
        let mut input = case.clone();
        input["partition_secs"] = json!([0, 0]);
        input["fork"] = json!(false);
        assert_eq!(normalized(input.clone()), case);
        input["schedule"]["rounds"][0]["delay_ms"] = json!(2);
        assert_ne!(normalized(input), case);
    }

    #[test]
    fn reject_incomplete_and_trailing_journal_events() -> Result<()> {
        let mut saved: Value = serde_json::from_str(include_str!(
            "../../../sync/src/relayer/tests/fixtures/traces/partitioned-forks.json"
        ))?;
        let full = saved["expected"].as_str().unwrap().to_owned();
        saved["expected"] = json!(full.rsplit_once("complete ").unwrap().0);
        assert!(transitions(&saved).is_err());
        saved["expected"] = json!(format!("{full}\ncomplete duplicate"));
        assert!(transitions(&saved).is_err());
        Ok(())
    }

    #[test]
    fn missing_step_blocks_trends() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let dir = root.join("001");
        std::fs::create_dir(&dir)?;
        let saved: Value = serde_json::from_str(include_str!(
            "../../../sync/src/relayer/tests/fixtures/traces/partitioned-forks.json"
        ))?;
        write(dir.join("case.json"), &saved["case"])?;
        write(dir.join("recording.json"), &saved)?;
        write(
            dir.join("coverage.json"),
            &json!({"transitions": transitions(&saved)?}),
        )?;
        let legacy = summarize(root)?;
        assert_eq!(legacy["incomplete"], json!(["000"]));
        let count: u64 = legacy["verified"]
            .as_object()
            .unwrap()
            .iter()
            .filter(|(k, _)| k.starts_with("blocks:"))
            .map(|(_, v)| v.as_u64().unwrap())
            .sum();
        assert_eq!(count, 8);
        write(root.join("campaign.json"), &json!({"count":3}))?;
        let report = summarize(root)?;
        assert_eq!(
            report["incomplete"],
            json!(["000", "002", "late-backup", "protocol-checks"])
        );
        let path = root.join("report.json");
        assert!(trend(&[&path, &path], None).is_err());
        let other = root.join("other.json");
        write(&other, &json!({"edges":{"x":1},"failure_groups":{}}))?;
        assert!(trend(&[&other, &other], Some(&path)).is_err());
        Ok(())
    }

    #[test]
    fn reject_block_order_drift_after_restart() -> Result<()> {
        let mut saved: Value = serde_json::from_str(include_str!(
            "../../../sync/src/relayer/tests/fixtures/traces/partitioned-forks.json"
        ))?;
        transitions(&saved)?;
        let journal = saved["expected"].as_str().unwrap();
        let mut changed = saved.clone();
        changed["expected"] = json!(journal.replacen(
            "round=4 source=1 failover=false reverse=false",
            "round=4 source=1 failover=false reverse=true",
            1
        ));
        assert!(transitions(&changed).is_err());
        saved["case"]["schedule"]["rounds"][4]["reverse"] = json!(true);
        assert!(transitions(&saved).is_err());
        Ok(())
    }

    #[test]
    fn require_all_protocol_checkpoints() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let mut saved: Value = serde_json::from_str(include_str!(
            "../../../sync/src/relayer/tests/fixtures/traces/protocol-checks.json"
        ))?;
        write(dir.join("case.json"), &saved["case"])?;
        assert_eq!(summarize(dir)?["incomplete"], json!(["."]));
        let path = dir.join("recording.json");
        write(&path, &saved)?;
        assert_eq!(
            summarize(dir)?["verified"]["tx pool: duplicate rejected"],
            1
        );
        saved["expected"] = json!(
            saved["expected"]
                .as_str()
                .unwrap()
                .replace("orphan stored\n", "")
        );
        write(&path, &saved)?;
        assert!(summarize(dir).is_err());
        let mut backup = json!({"case":{"scenario":"late-backup","seed":7},"expected":"seed=7 late-backup\nstalled tip=0 empty=69 elapsed=2000s\nrecovered tip=3"});
        write(dir.join("case.json"), &backup["case"])?;
        write(&path, &backup)?;
        assert_eq!(
            summarize(dir)?["verified"]["GetHeaders: empty reply followed by retry"],
            69
        );
        backup["expected"] = json!(
            backup["expected"]
                .as_str()
                .unwrap()
                .replace("seed=7", "seed=99")
        );
        write(&path, &backup)?;
        assert!(summarize(dir).is_err());
        Ok(())
    }

    #[test]
    fn distinguish_lost_unseen_and_incomplete() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = ["base", "first", "last"].map(|name| tmp.path().join(name));
        let [base, first, last] = &paths;
        write(base, &json!({"edges":{"x":1,"y":1}}))?;
        write(first, &json!({"edges":{"x":2,"z":1},"failure_groups":{}}))?;
        let mut end = json!({"edges":{"z":2},"failure_groups":{}});
        write(last, &end)?;
        let report = trend(&[first, last], Some(base))?;
        assert_eq!(report["never_seen"], json!(["y"]));
        assert_eq!(report["lost"], json!(["x"]));
        assert_eq!(report["counts"]["z"], json!([1, 2]));
        end["incomplete"] = json!(["001"]);
        write(last, &end)?;
        assert!(trend(&[first, last], None).is_err());
        end["incomplete"] = json!([]);
        end["failure_groups"] = json!({"error":["001"]});
        write(last, &end)?;
        assert!(trend(&[first, last], None).is_err());
        Ok(())
    }
}
