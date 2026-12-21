//! Mutate low-frequency transitions while preserving the two four-round stages.
use super::{
    number, read,
    replay::{Trace, trace},
    report, triage, worker, write,
};
use anyhow::{Context, Result, ensure};
use clap::{Arg, ArgMatches, Command, value_parser};
use rand::{Rng, SeedableRng, rngs::StdRng, seq::SliceRandom};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

const BASE: &str =
    include_str!("../../../sync/src/relayer/tests/fixtures/traces/partitioned-forks.json");
pub(super) const EXTRA_CASES: [&str; 2] = ["late-backup", "protocol-checks"];

pub(super) fn command() -> Command {
    Command::new("explore")
        .about("Explore six-node schedules with verified Sync/Relay checkpoints")
        .arg(
            Arg::new("output")
                .required(true)
                .value_parser(value_parser!(PathBuf)),
        )
        .arg(number("seed", "7"))
        .arg(number("count", "8").value_parser(value_parser!(u64).range(1..=100)))
        .arg(
            Arg::new("mode")
                .long("mode")
                .value_parser(["continuous", "interrupted"])
                .default_value("interrupted"),
        )
        .arg(
            Arg::new("combine")
                .long("combine")
                .value_parser(value_parser!(PathBuf))
                .conflicts_with("promote")
                .help("Import upstream faults from a continuous recording"),
        )
        .arg(
            Arg::new("promote")
                .long("promote")
                .value_parser(value_parser!(PathBuf))
                .help("Recheck pending cases before export to a corpus"),
        )
}

fn initial(seed: u64, continuous: bool, donor: Option<&Value>) -> Result<Value> {
    let mut case = serde_json::from_str::<Value>(BASE)?["case"].take();
    if continuous {
        ensure!(donor.is_none(), "--combine requires interrupted mode");
        for action in case["schedule"]["rounds"].as_array_mut().unwrap() {
            action["fork"] = json!(false);
        }
        return Ok(
            json!({"scenario":"continuous","nodes":6,"rounds_per_stage":4,"seed":seed,"schedule":case["schedule"]}),
        );
    }
    if let Some(recording) = donor {
        let source = &recording["case"];
        ensure!(
            source["scenario"] == "continuous"
                && source["nodes"] == 6
                && source["rounds_per_stage"] == 4
                && source["schedule"]["version"] == 1
                && source["schedule"]["rounds"]
                    .as_array()
                    .is_some_and(|a| a.len() == 8),
            "expected a six-node continuous recording with four rounds per stage"
        );
        report::transitions(recording)?;
        let mut changed = false;
        for i in 0..8 {
            let a = &mut case["schedule"]["rounds"][i];
            for key in ["primary", "failover", "reverse", "duplicate", "delay_ms"] {
                let value = source["schedule"]["rounds"][i]
                    .get(key)
                    .context("missing upstream fault")?;
                changed |= a[key] != *value;
                a[key] = value.clone();
            }
        }
        ensure!(changed, "choose a recording with different upstream faults");
    }
    Ok(case)
}

fn mutate(case: &mut Value, index: usize, rng: &mut StdRng) {
    let a = &mut case["schedule"]["rounds"][index];
    a["failover"] = json!(!a["failover"].as_bool().unwrap());
    for key in ["switch_source", "reverse", "duplicate"] {
        a[key] = json!(rng.gen_bool(0.5));
    }
    a["delay_ms"] = json!([0, 1, 200].choose(rng).unwrap());
    let leaves = a["downstream"].as_array_mut().unwrap();
    leaves.shuffle(rng);
    // Round two of each stage must retain its fork reconnect.
    if index % 4 == 1 {
        leaves.fill(json!({"deliver":{"delay_ms":0,"duplicate":false}}));
        *leaves.choose_mut(rng).unwrap() = match rng.gen_range(0..3) {
            0 => json!("drop"),
            n => json!({"reannounce":{"reconnect":n==1}}),
        };
    }
}

fn explore(
    root: &Path,
    seed: u64,
    count: usize,
    mut case: Value,
    mut record: impl FnMut(&Path, &Value) -> Result<Value>,
) -> Result<()> {
    let mut before = [120, 0, 1, 600, 1800];
    let mut after = [600, 0, 1, 120, 1800];
    let mut timing = StdRng::seed_from_u64(seed);
    before[1..].shuffle(&mut timing);
    after[1..].shuffle(&mut timing);
    let mut rng = StdRng::seed_from_u64(seed);
    let mut parents = BTreeMap::new();
    let mut hits = BTreeMap::<String, usize>::new();
    let mut scores = BTreeMap::<String, usize>::new();
    let mut seen = HashSet::new();
    let mut origin = Value::Null;
    let mut index = 0usize;
    for step in 0..count {
        // Rotate through the full product independently of edge selection.
        if case["scenario"] == "interrupted" {
            case["partition_secs"] = json!([before[step % 5], after[(step + step / 5) % 5]]);
        }
        while !seen.insert(case.to_string()) {
            case["schedule"]["rounds"][index]["delay_ms"] = json!(rng.gen_range(0..=200));
        }
        let folder = root.join(format!("{step:03}"));
        let saved = record(&folder, &case)?;
        let edges = report::transitions(&saved)?;
        for (i, edge) in edges.iter().enumerate() {
            parents
                .entry(edge.clone())
                .or_insert_with(|| (step, case.clone(), i));
            *hits.entry(edge.clone()).or_default() += 1;
            *scores.entry(edge.clone()).or_default() += 1;
        }
        write(
            folder.join("coverage.json"),
            &json!({"seed":seed,"origin":origin,"transitions":edges,"coverage":hits}),
        )?;
        println!("step={step} transitions={}", hits.len());
        // Charge selections too, so a disappearing edge cannot monopolize mutations.
        let rare = scores.values().min().unwrap();
        let choices = scores
            .iter()
            .filter_map(|(k, v)| (v == rare).then_some(k))
            .collect::<Vec<_>>();
        let edge = (*choices.choose(&mut rng).unwrap()).clone();
        *scores.get_mut(&edge).unwrap() += edges.len();
        let (parent, base, i) = &parents[&edge];
        index = *i;
        origin = json!({"parent":parent,"round":index,"edge":edge});
        case = base.clone();
        mutate(&mut case, index, &mut rng);
    }
    Ok(())
}

pub(super) fn run(args: &ArgMatches) -> Result<()> {
    let root = std::path::absolute(args.get_one::<PathBuf>("output").unwrap())?;
    if let Some(corpus) = args.get_one::<PathBuf>("promote") {
        return triage::promote(
            &worker::executable(false)?,
            &root,
            &std::path::absolute(corpus)?,
        );
    }
    let seed = *args.get_one::<u64>("seed").unwrap();
    let count = *args.get_one::<u64>("count").unwrap() as usize;
    let continuous = args.get_one::<String>("mode").unwrap() == "continuous";
    let donor = args.get_one::<PathBuf>("combine").map(read).transpose()?;
    let first = initial(seed, continuous, donor.as_ref())?;
    let binary = worker::executable(false)?;
    fs::create_dir_all(root.parent().context("missing output parent")?)?;
    fs::create_dir(&root)?;
    // Record the plan before the first worker starts, including steps never reached.
    write(root.join("campaign.json"), &json!({"count": count}))?;
    let record = |dir: &Path, case: &Value| -> Result<Value> {
        fs::create_dir(dir)?;
        let input = dir.join("case.json");
        let saved = dir.join("recording.json");
        write(&input, case)?;
        if let Err(err) = trace(&binary, dir, &input, Trace::Record(&saved), true) {
            if let Err(reason) = triage::reduce(&binary, dir, case) {
                eprintln!("Could not reduce case: {reason:#}");
            }
            return Err(err);
        }
        read(saved)
    };
    let result = explore(&root, seed, count, first, record).and_then(|()| {
        for scenario in EXTRA_CASES {
            record(
                &root.join(scenario),
                &json!({"scenario":scenario,"seed":seed}),
            )?;
        }
        Ok(())
    });
    report::summarize(&root)?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn feedback_and_fork_invariants() -> Result<()> {
        let mut recording: Value = serde_json::from_str(BASE)?;
        let edges = report::transitions(&recording)?;
        assert!(edges[4].starts_with("restart ->"));
        assert!(edges[2].contains("reconnected/partitioned-fork"));
        for i in 0..8 {
            let mut child = recording["case"].clone();
            mutate(&mut child, i, &mut StdRng::seed_from_u64(7));
            let action = &child["schedule"]["rounds"][i];
            assert_ne!(
                action["failover"],
                recording["case"]["schedule"]["rounds"][i]["failover"]
            );
            if action["fork"] == true {
                assert!(
                    action["downstream"]
                        .as_array()
                        .unwrap()
                        .contains(&json!({"reannounce":{"reconnect":true}}))
                );
            }
        }
        recording["expected"] = json!(
            recording["expected"]
                .as_str()
                .unwrap()
                .replace("verified round=2", "verified round=5")
        );
        assert!(report::transitions(&recording).is_err());
        Ok(())
    }

    #[test]
    fn combine_preserves_indices_and_downstream() -> Result<()> {
        let mut donor: Value = serde_json::from_str(BASE)?;
        // A continuous run reopens once without the interrupted attempt or second seed.
        donor["case"] = initial(19, true, None)?;
        let log = donor["expected"].as_str().unwrap();
        let (before, restart) = log.split_once("round=4 ").unwrap();
        let (_, after) = restart.split_once("reopened ").unwrap();
        let log = format!("{before}reopened {after}");
        let fork = regex::Regex::new(r" replaced=[^\n]+ pool=")?;
        donor["expected"] = json!(fork.replace_all(&log, " pool="));
        let mut expected = initial(7, false, None)?;
        for i in 0..8 {
            donor["case"]["schedule"]["rounds"][i]["delay_ms"] = json!(i);
            expected["schedule"]["rounds"][i]["delay_ms"] = json!(i);
        }
        assert_eq!(initial(7, false, Some(&donor))?, expected);
        donor["case"]["nodes"] = json!(3);
        assert!(initial(7, false, Some(&donor)).is_err());
        Ok(())
    }

    #[test]
    fn hundred_inputs_cover_every_duration_pair_and_spread_selection() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let mut inputs = HashSet::new();
        let mut pairs = HashSet::new();
        let base: Value = serde_json::from_str(BASE)?;
        explore(root, 7, 100, initial(7, false, None)?, |dir, case| {
            assert!(inputs.insert(case.to_string()));
            pairs.insert(case["partition_secs"].clone());
            fs::create_dir(dir)?;
            // Feed a fixed checkpoint sequence to isolate the mutation policy.
            Ok(base.clone())
        })?;
        for a in [0, 1, 120, 600, 1800] {
            for b in [0, 1, 120, 600, 1800] {
                assert!(pairs.contains(&json!([a, b])));
            }
        }
        let mut choices = HashSet::new();
        for i in 1..5 {
            let report = read(root.join(format!("{i:03}/coverage.json")))?;
            assert!(choices.insert(report["origin"]["edge"].clone()));
        }
        let last = read(root.join("099/coverage.json"))?;
        assert_eq!(
            last["coverage"]
                .as_object()
                .unwrap()
                .values()
                .map(|v| v.as_u64().unwrap())
                .sum::<u64>(),
            800
        );
        Ok(())
    }
}
