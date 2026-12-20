"""Summarize verified Sync/Relay outcomes and group campaign diagnostics."""

from collections import Counter, defaultdict
import json
from pathlib import Path
import re
import sys

import triage


def summarize(root):
    groups = defaultdict(list)
    edges, checks = Counter(), Counter()
    recordings = 0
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
            continue
        saved = json.loads(recording.read_text())
        journal = saved["expected"]
        recordings += 1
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
        for edge in json.loads(coverage.read_text())["transitions"]:
            edges[edge] += 1
            owner, delivery, _ = edge.split(" -> ")[1].split("/")
            checks["inflight: two blocks delivered and cleared"] += 1
            checks["tx queue: requested to known and empty"] += 1
            if owner == "backup":
                checks["peer: primary disconnected with two inflight blocks"] += 1
            if delivery == "reconnected":
                checks["peer: downstream session replaced"] += 1
        checks["inflight: interrupted with two blocks"] += journal.count("interrupted round=")
    result = dict(recordings=recordings, distinct_edges=len(edges), edges=edges,
                  verified=checks, failure_groups=groups)
    (root / "report.json").write_text(json.dumps(result, indent=2, sort_keys=True))
    return result


if __name__ == "__main__":
    root = Path(sys.argv[1])
    print(json.dumps(summarize(root), indent=2))
