//! Count only completed rounds. The partial download before restart has no verified marker.
use super::{read, triage, write};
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
    for line in saved["expected"]
        .as_str()
        .context("missing checkpoints")?
        .lines()
    {
        if line.starts_with("reopened ") {
            previous = "restart".into();
            sessions = None;
        }
        if !line.starts_with("verified ") {
            continue;
        }
        let parts = CHECK.captures(line).context("invalid checkpoint")?;
        ensure!(
            parts[1].parse::<usize>()? == edges.len(),
            "unexpected checkpoint: {line}"
        );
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
        } else if line.contains(" partition_secs=0 ") {
            "fork"
        } else {
            "partitioned-fork"
        };
        let state = format!("{owner}/{delivery}/{chain}");
        edges.push(format!("{previous} -> {state}"));
        previous = state;
    }
    ensure!(
        edges.len() == 8,
        "expected two stages of four verified rounds"
    );
    Ok(edges)
}

type Counts = BTreeMap<String, u64>;

pub(super) fn summarize(root: &Path) -> Result<Value> {
    let mut groups = BTreeMap::<String, Vec<PathBuf>>::new();
    let mut incomplete = Vec::new();
    let mut edges = Counts::new();
    let mut checks = Counts::new();
    let mut recordings = 0;
    for entry in walkdir::WalkDir::new(root).sort_by_file_name() {
        let entry = entry?;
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
        let relative = folder.strip_prefix(root)?;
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
            incomplete.push(label.to_owned());
            continue;
        }
        let saved = read(&file)?;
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
                ensure!(
                    rounds.len() == verified.len()
                        && read(folder.join("coverage.json"))?["transitions"] == json!(verified),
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
    let result = json!({"recordings":recordings,"distinct_edges":edges.len(),"edges":edges,"verified":checks,"failure_groups":groups,"incomplete":incomplete});
    write(root.join("report.json"), &result)?;
    Ok(result)
}

fn trend(paths: &[&PathBuf], baseline: Option<&PathBuf>) -> Result<Value> {
    let mut history = Vec::new();
    let mut seen = BTreeSet::new();
    for path in paths {
        let mut report = read(path)?;
        let counts: Counts = serde_json::from_value(report["edges"].take())?;
        ensure!(
            !counts.is_empty()
                && report["failure_groups"] == json!({})
                && (report.get("incomplete").is_none() || report["incomplete"] == json!([])),
            "expected a successful campaign in {}",
            path.display()
        );
        seen.extend(counts.keys().cloned());
        history.push(counts);
    }
    let reference: BTreeSet<_> = match baseline {
        Some(path) => read(path)?["edges"]
            .as_object()
            .context("missing baseline edges")?
            .keys()
            .cloned()
            .collect(),
        None => BTreeSet::new(),
    };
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
        let backup = json!({"case":{"scenario":"late-backup","seed":7},"expected":"stalled tip=0 empty=69 elapsed=2000s\nrecovered tip=3"});
        write(dir.join("case.json"), &backup["case"])?;
        write(&path, &backup)?;
        assert_eq!(
            summarize(dir)?["verified"]["GetHeaders: empty reply followed by retry"],
            69
        );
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
