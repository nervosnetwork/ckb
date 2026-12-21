//! Keep repeated panics separate from diagnostic-only timeouts and divergence.
use super::{
    read,
    replay::{Trace, trace},
    write,
};
use anyhow::{Context, Result, ensure};
use regex::Regex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    sync::LazyLock,
};

// Match the sorted JSON encoding used by existing corpus names and failure groups.
fn digest(value: &Value) -> String {
    fn encode(v: &Value) -> String {
        match v {
            Value::Object(map) => {
                let fields = map
                    .iter()
                    .collect::<BTreeMap<_, _>>()
                    .into_iter()
                    .map(|(k, v)| format!("{}: {}", json!(k), encode(v)))
                    .collect::<Vec<_>>();
                format!("{{{}}}", fields.join(", "))
            }
            Value::Array(a) => format!("[{}]", a.iter().map(encode).collect::<Vec<_>>().join(", ")),
            _ => v.to_string(),
        }
    }
    format!("{:x}", Sha256::digest(encode(value)))
}

fn milestone(line: &str) -> &str {
    static START: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:(?:verified |interrupted )?round=\d+|reopened|complete|seed=\d+)").unwrap()
    });
    START
        .find(line)
        .map_or_else(|| line.split(' ').next().unwrap(), |m| m.as_str())
}

fn fields(line: &str) -> BTreeMap<&str, &str> {
    static FIELD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(\w+)=(\[[^]]*\]|\S+)").unwrap());
    FIELD
        .captures_iter(line)
        .map(|c| {
            let [k, v] = c.extract().1;
            (k, v)
        })
        .collect()
}

fn signature(folder: &Path) -> Result<Option<Value>> {
    let timeout = folder.join("timeout.txt");
    if timeout.exists() {
        return Ok(Some(json!([
            "timeout",
            fs::read_to_string(timeout)?.trim()
        ])));
    }
    let Some(path) = artifacts(folder, 2, "failure.json")?.into_iter().next() else {
        return Ok(None);
    };
    let failure = read(path)?;
    let [a, b] = failure["attempts"]
        .as_array()
        .context("missing attempts")?
        .as_slice()
    else {
        anyhow::bail!("expected two attempts")
    };
    let left = a["journal"].as_str().context("missing journal")?;
    if a == b {
        return Ok(a["panic"].as_str().filter(|s| !s.is_empty()).map(|p| {
            json!([
                "panic",
                p,
                milestone(left.trim().lines().last().unwrap_or(""))
            ])
        }));
    }
    let right = b["journal"].as_str().context("missing journal")?;
    let mut l = left.lines();
    let mut r = right.lines();
    let (x, y) = loop {
        let pair = (l.next(), r.next());
        if pair.0.is_none() || pair.0 != pair.1 {
            break pair;
        }
    };
    let mut observed = [
        (
            milestone(x.unwrap_or("end")),
            a["panic"].as_str().unwrap_or(""),
        ),
        (
            milestone(y.unwrap_or("end")),
            b["panic"].as_str().unwrap_or(""),
        ),
    ];
    observed.sort();
    let mut changed = BTreeSet::new();
    if let (Some(x), Some(y)) = (x, y) {
        let (x, y) = (fields(x), fields(y));
        for k in x.keys().chain(y.keys()) {
            if x.get(k) != y.get(k) {
                changed.insert(*k);
            }
        }
    }
    Ok(Some(json!(["divergence", observed, changed])))
}

fn artifacts(root: &Path, depth: usize, name: &str) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for entry in walkdir::WalkDir::new(root)
        .min_depth(depth)
        .max_depth(depth)
        .sort_by_file_name()
    {
        let entry = entry?;
        if entry.file_type().is_file()
            && entry.file_name() == name
            && entry
                .path()
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|s| s.to_string_lossy().starts_with("p2p-trace-"))
        {
            out.push(entry.into_path());
        }
    }
    Ok(out)
}

pub(super) fn classify(folder: &Path) -> Result<Option<String>> {
    let Some(key) = signature(folder)? else {
        return Ok(None);
    };
    let mut data = json!({"scenario":read(folder.join("case.json"))?["scenario"],"signature":key});
    let group = digest(&data);
    data["group"] = json!(group);
    write(folder.join("classification.json"), &data)?;
    Ok(Some(group))
}

fn simplify(
    case: &Value,
    mut repeats: impl FnMut(&Value) -> Result<bool>,
) -> Result<Option<Value>> {
    if !case["schedule"]["rounds"].is_array() || !repeats(case)? {
        return Ok(None);
    }
    let mut best = case.clone();
    for key in [
        "delay_ms",
        "duplicate",
        "reverse",
        "switch_source",
        "failover",
    ] {
        let mut candidate = best.clone();
        for action in candidate["schedule"]["rounds"].as_array_mut().unwrap() {
            action[key] = if key == "delay_ms" {
                json!(0)
            } else {
                json!(false)
            };
        }
        if candidate != best && repeats(&candidate)? {
            best = candidate;
        }
    }
    Ok((best != *case && repeats(&best)?).then_some(best))
}

pub(super) fn reduce(binary: &Path, folder: &Path, case: &Value) -> Result<()> {
    let Some(key) = signature(folder)? else {
        return Ok(());
    };
    if key[0] == "panic" {
        for failure in artifacts(folder, 2, "failure.json")? {
            let pending = failure.with_file_name("pending.json");
            trace(binary, folder, &failure, Trace::Minimize(&pending), true)?;
            println!("Pending regression: {}", pending.display());
        }
        return Ok(());
    }
    if key[0] == "timeout" && key[1].as_str().unwrap().ends_with(" unknown") {
        return Ok(());
    }
    let best = simplify(case, |candidate| {
        for _ in 0..2 {
            let tmp = tempfile::tempdir_in(folder)?;
            let source = tmp.path().join("case.json");
            write(&source, candidate)?;
            if trace(binary, tmp.path(), &source, Trace::Replay, true).is_ok()
                || signature(tmp.path())?.as_ref() != Some(&key)
            {
                return Ok(false);
            }
        }
        Ok(true)
    })?;
    if let Some(best) = best {
        write(folder.join("diagnostic.json"), &best)?;
    }
    Ok(())
}

pub(super) fn promote(binary: &Path, root: &Path, corpus: &Path) -> Result<()> {
    let pending = artifacts(root, 3, "pending.json")?;
    ensure!(!pending.is_empty(), "no pending regressions");
    fs::create_dir_all(corpus)?;
    let mut failed = false;
    for path in pending {
        let data = read(&path)?;
        let case = data.get("case").context("missing case")?;
        let output = corpus.join(format!("guided-{}.json", &digest(case)[..16]));
        let folder = path.parent().unwrap();
        let result = if output.exists() {
            ensure!(
                read(&output)? == *case,
                "conflicting corpus entry: {}",
                output.display()
            );
            trace(binary, folder, &output, Trace::Replay, true)
        } else {
            trace(binary, folder, &path, Trace::Promote(&output), true)
        };
        if let Err(err) = result {
            eprintln!("{err:#}");
            failed = true;
        }
    }
    ensure!(!failed, "failed to promote one or more regressions");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn divergence_tracks_changed_fields_independent_of_order() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let dir = root.join("p2p-trace-test");
        fs::create_dir(&dir)?;
        let file = dir.join("failure.json");
        let mut attempts=[2,3].map(|n|json!({"journal":format!("verified round=4 sessions=[SessionId(1), SessionId({n})] pool=1"),"panic":null}));
        write(&file, &json!({"attempts":attempts}))?;
        let key = signature(root)?.unwrap();
        assert_eq!(key[2], json!(["sessions"]));
        attempts.reverse();
        write(&file, &json!({"attempts":attempts}))?;
        assert_eq!(signature(root)?.unwrap(), key);
        let case = json!({"scenario":"continuous","schedule":{"rounds":[]}});
        write(root.join("case.json"), &case)?;
        assert!(classify(root)?.is_some());
        // Even a failed launch cannot promote an unstable observation.
        reduce(&root.join("no-worker"), root, &case)?;
        assert!(!dir.join("pending.json").exists());
        assert!(!root.join("diagnostic.json").exists());
        Ok(())
    }

    #[test]
    fn require_repeated_signature_and_known_phase() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let case = json!({"schedule":{"rounds":[{"delay_ms":1,"duplicate":false,"failover":true,"reverse":false,"switch_source":false}]}});
        fs::write(root.join("timeout.txt"), "resume unknown")?;
        reduce(&root.join("no-worker"), root, &case)?;
        assert!(!root.join("diagnostic.json").exists());
        let mut calls = 0;
        let reduced = simplify(&case, |c| {
            calls += 1;
            Ok(c["schedule"]["rounds"][0]["failover"] == true)
        })?
        .unwrap();
        assert_eq!(calls, 4);
        assert_eq!(reduced["schedule"]["rounds"][0]["delay_ms"], 0);
        assert_eq!(reduced["schedule"]["rounds"][0]["failover"], true);
        assert!(simplify(&case, |_| Ok(false))?.is_none());
        Ok(())
    }
}
