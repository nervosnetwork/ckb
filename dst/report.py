"""Summarize verified Sync/Relay outcomes and group campaign diagnostics."""

import argparse
from collections import Counter, defaultdict
import json
from pathlib import Path
import re

import triage


def summarize(root):
    groups = defaultdict(list)
    edges, checks = Counter(), Counter()
    recordings = 0
    incomplete = []
    for folder in sorted(root.glob("**/case.json")):
        folder = folder.parent
        if folder.name.startswith("p2p-trace-"):
            continue
        key = triage.classify(folder)
        if key:
            entry = json.loads((folder / "classification.json").read_text())
            groups[entry["group"]].append(str(folder.relative_to(root)))
        recording = folder / "recording.json"
        if not recording.exists():
            incomplete.append(str(folder.relative_to(root)))
            continue
        saved = json.loads(recording.read_text())
        journal = saved["expected"]
        recordings += 1
        if saved["case"]["scenario"] == "protocol-checks":
            markers = ["ibd reassigned", "orphan stored", "orphan connected", "duplicate rejected"]
            if journal.splitlines() != [f"seed={saved['case']['seed']} protocol-checks", *markers]:
                raise ValueError(f"incomplete protocol checkpoints in {recording}")
            checks["IBD: reassigned after disconnect"] += 1
            checks["orphan: stored and connected after parent"] += 1
            checks["tx pool: duplicate rejected"] += 1
            continue
        if saved["case"]["scenario"] == "late-backup":
            empty = int(re.search(r"stalled tip=0 empty=(\d+)", journal)[1])
            checks["GetHeaders: empty reply followed by retry"] += empty
            checks["peer: replacement extended tip"] += 1
            continue
        coverage = folder / "coverage.json"
        if not coverage.exists():
            raise ValueError(f"missing {coverage}")
        # Count only invariants checked by follow() and receive_transaction()
        # before each verified checkpoint. Exclude the interrupted partial round.
        rounds = saved["case"]["schedule"]["rounds"]
        transitions = json.loads(coverage.read_text())["transitions"]
        if len(rounds) != len(transitions):
            raise ValueError(f"round count mismatch in {recording}")
        for action, edge in zip(rounds, transitions):
            edges[edge] += 1
            owner, delivery, _ = edge.split(" -> ")[1].split("/")
            # receive_blocks checks ownership and consecutive heights before delivery.
            order = "descending" if action["reverse"] else "ascending"
            checks[f"blocks: scheduled on {owner}, delivered {order}"] += 1
            checks["inflight: two blocks delivered and cleared"] += 1
            checks["tx queue: requested to known and empty"] += 1
            if owner == "backup":
                checks["peer: primary disconnected with two inflight blocks"] += 1
            if delivery == "reconnected":
                checks["peer: downstream session replaced"] += 1
        checks["inflight: interrupted with two blocks"] += journal.count("interrupted round=")
    result = dict(recordings=recordings, distinct_edges=len(edges), edges=edges,
                  verified=checks, failure_groups=groups, incomplete=incomplete)
    (root / "report.json").write_text(json.dumps(result, indent=2, sort_keys=True))
    return result


def trend(paths, baseline=None):
    """Compare completed campaigns in caller-supplied chronological order."""
    history = []
    for path in paths:
        report = json.loads(path.read_text())
        if report["failure_groups"] or report.get("incomplete") or not report["edges"]:
            raise ValueError(f"expected a successful campaign in {path}")
        history.append(report["edges"])
    reference = set(json.loads(baseline.read_text())["edges"]) if baseline else set()
    seen = set().union(*history)
    return dict(reports=[str(path) for path in paths],
                never_seen=sorted(reference - seen),
                lost=sorted(seen - history[-1].keys()),
                counts={edge: [run.get(edge, 0) for run in history]
                        for edge in sorted(reference | seen)})


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", nargs="?", type=Path)
    parser.add_argument("--trend", nargs="+", type=Path, metavar="REPORT")
    parser.add_argument("--baseline", type=Path, help="reference report for never-seen edges")
    args = parser.parse_args()
    if args.trend:
        if args.root or len(args.trend) < 2:
            parser.error("pass at least two reports after --trend and no campaign directory")
        result = trend(args.trend, args.baseline)
    else:
        if not args.root or args.baseline:
            parser.error("supply a campaign directory or use --trend")
        result = summarize(args.root)
    print(json.dumps(result, indent=2))
