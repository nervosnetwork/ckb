"""Group trace failures and conservatively simplify unstable six-node cases."""

from copy import deepcopy
import hashlib
import json
from pathlib import Path
import re
import tempfile


def milestone(line):
    # Keep the phase and round, ignoring transaction hashes and timing.
    match = re.match(r"((?:verified |interrupted )?round=\d+|reopened|complete|seed=\d+)", line)
    return match[1] if match else line.split(" ", 1)[0]


def signature(folder):
    timeout = folder / "timeout.txt"
    if timeout.exists():
        return ("timeout", timeout.read_text().strip())
    failure = next(folder.glob("p2p-trace-*/failure.json"), None)
    if failure is None:
        return None
    a, b = json.loads(failure.read_text())["attempts"]
    if a == b:
        if not a["panic"]:
            return None
        return ("panic", a["panic"], milestone(a["journal"].strip().split("\n")[-1]))
    left, right = a["journal"].splitlines(), b["journal"].splitlines()
    index = next((i for i, (x, y) in enumerate(zip(left, right)) if x != y),
                 min(len(left), len(right)))
    def observation(lines, panic):
        line = lines[index] if index < len(lines) else "end"
        return (milestone(line), panic or "")
    fields = []
    if index < min(len(left), len(right)):
        def values(line):
            return dict(re.findall(r"(\w+)=(\[[^]]*\]|\S+)", line))
        x, y = values(left[index]), values(right[index])
        fields = sorted(k for k in x.keys() | y.keys() if x.get(k) != y.get(k))
    return ("divergence", sorted([observation(left, a["panic"]),
                                  observation(right, b["panic"])]), fields)


def classify(folder):
    key = signature(folder)
    if key is None:
        return None
    case = json.loads((folder / "case.json").read_text())
    data = dict(scenario=case["scenario"], signature=key)
    digest = hashlib.sha256(json.dumps(data, sort_keys=True).encode()).hexdigest()
    (folder / "classification.json").write_text(json.dumps(dict(data, group=digest), indent=2))
    return key


def simplify(case, reproduces):
    best = deepcopy(case)
    for field, value in (("delay_ms", 0), ("duplicate", False), ("reverse", False),
                         ("switch_source", False), ("failover", False)):
        candidate = deepcopy(best)
        for action in candidate["schedule"]["rounds"]:
            action[field] = value
        if candidate != best and reproduces(candidate):
            best = candidate
    return best


def reduce_unstable(folder, key, replay):
    # Keep unstable evidence separate from promotable, reproducible panics.
    case = json.loads((folder / "case.json").read_text())
    if not case.get("schedule"):
        return

    def repeats(candidate):
        for _ in range(2):
            with tempfile.TemporaryDirectory(dir=folder) as tmp:
                work = Path(tmp)
                source = work / "case.json"
                source.write_text(json.dumps(candidate))
                if not replay(work, "--trace", source) or signature(work) != key:
                    return False
        return True

    # A missing watchdog checkpoint cannot distinguish two stalled phases.
    if key[0] == "timeout" and key[1].endswith(" unknown"):
        return
    if repeats(case):
        best = simplify(case, repeats)
        if best != case and repeats(best):
            (folder / "diagnostic.json").write_text(json.dumps(best, indent=2))
