"""Explore six-node restart schedules using verified protocol transitions."""

import argparse
from collections import Counter
from copy import deepcopy
import hashlib
import json
import os
from pathlib import Path
import random
import re
import subprocess
import sys

import report as campaign_report
import triage

DRIVER = Path(__file__).with_name("replay.py").resolve()
BASE = DRIVER.parents[1] / "sync/src/relayer/tests/fixtures/traces/partitioned-forks.json"
CHECKPOINT = re.compile(
    r"verified round=(\d+) owner=SessionId\((\d+)\) synced=3 "
    r"delivered=\[([\d, ]*)\] sessions=\[([^]]+)\]"
)


def transitions(journal):
    """Ignore hashes and raw session numbers, which vary with the round."""
    previous, sessions = "start", None
    edges = []
    for line in journal.splitlines():
        if line.startswith("reopened "):
            previous, sessions = "restart", None
        if not line.startswith("verified "):
            continue
        match = CHECKPOINT.match(line)
        if not match or int(match[1]) != len(edges):
            raise ValueError(f"unexpected checkpoint: {line}")
        # Round::peer assigns the primary the even id and backup the odd id.
        owner = "backup" if int(match[2]) % 2 else "primary"
        delivery = "full" if match[3] == "0, 1, 2" else "loss"
        if sessions is not None and sessions != match[4]:
            delivery = "reconnected"
        sessions = match[4]
        chain = "extend"
        if " replaced=" in line:
            chain = "fork" if " partition_secs=0 " in line else "partitioned-fork"
        state = f"{owner}/{delivery}/{chain}"
        edges.append(f"{previous} -> {state}")
        previous = state
    if len(edges) != 8:
        raise ValueError("expected two stages of four verified rounds")
    return edges


def mutate(parent, index, rng):
    case = deepcopy(parent)
    action = case["schedule"]["rounds"][index]
    action["failover"] = not action["failover"]
    for key in ("switch_source", "reverse", "duplicate"):
        action[key] = bool(rng.getrandbits(1))
    action["delay_ms"] = rng.choice([0, 1, 200])
    leaves = action["downstream"]
    rng.shuffle(leaves)
    if index % 4 == 1:
        leaves[:] = [{"deliver": {"delay_ms": 0, "duplicate": False}} for _ in leaves]
        leaves[rng.randrange(3)] = rng.choice([
            "drop", {"reannounce": {"reconnect": True}},
            {"reannounce": {"reconnect": False}},
        ])
    return case


def replay(directory, *args):
    env = dict(os.environ, CKB_DST_FAILURE_DIR=str(directory))
    env.setdefault("CKB_DST_TRACE_TIMEOUT_SECS", "180")
    return subprocess.run([sys.executable, DRIVER, *args], env=env).returncode


def archive(folder):
    # A watchdog or build failure may leave only logs. Do not invent a case.
    for failure in sorted(folder.glob("p2p-trace-*/failure.json")):
        a, b = json.loads(failure.read_text())["attempts"]
        if a != b or a["panic"] is None:
            print(f"Keeping divergent observations at {failure}", file=sys.stderr)
            continue
        pending = failure.with_name("pending.json")
        if replay(folder, "--minimize-trace", pending, failure):
            print(f"Reduction failed, original retained at {failure}", file=sys.stderr)
        else:
            print(f"Pending regression: {pending}")


def promote(root, corpus):
    pending = sorted(root.glob("*/p2p-trace-*/pending.json"))
    if not pending:
        raise SystemExit("no pending regressions")
    corpus.mkdir(parents=True, exist_ok=True)
    failed = False
    for path in pending:
        case = json.loads(path.read_text())["case"]
        digest = hashlib.sha256(json.dumps(case, sort_keys=True).encode()).hexdigest()
        output = corpus / f"guided-{digest[:16]}.json"
        if output.exists():
            if json.loads(output.read_text()) != case:
                raise SystemExit(f"conflicting corpus entry: {output}")
            failed |= bool(replay(path.parent, "--trace", output))
        else:
            failed |= bool(replay(path.parent, "--promote-trace", output, path))
    return int(failed)


def partition_pairs(seed):
    # Rotate through the full product. Each aligned group of five
    # steps exercises each duration on each side of the restart.
    rng = random.Random(seed)
    before, after = [120], [600]
    for durations in (before, after):
        durations.extend(rng.sample(sorted({0, 1, 120, 600, 1800} - set(durations)), 4))
    return [[value, after[(index + shift) % 5]]
            for shift in range(5) for index, value in enumerate(before)]


def combine(case, recording):
    """Carry upstream faults into a restart run without moving downstream events."""
    donor = recording["case"]
    if (donor["scenario"] != "continuous" or donor["nodes"] != 6
            or donor["rounds_per_stage"] != 4 or donor["schedule"]["version"] != 1
            or len(donor["schedule"]["rounds"]) != 8):
        raise ValueError("expected a six-node continuous recording with four rounds per stage")
    transitions(recording["expected"])
    mixed = deepcopy(case)
    for action, other in zip(mixed["schedule"]["rounds"], donor["schedule"]["rounds"]):
        for field in ("primary", "failover", "reverse", "duplicate", "delay_ms"):
            action[field] = other[field]
    if mixed == case:
        raise ValueError("choose a recording with different upstream faults")
    return mixed


def explore(root, seed, count, mode="interrupted", donor=None):
    rng = random.Random(seed)
    hits = Counter()
    selected = Counter()
    parents = {}
    case = json.loads(BASE.read_text())["case"]
    if donor is not None:
        case = combine(case, json.loads(donor.read_text()))
    if mode == "continuous":
        case = dict(scenario=mode, nodes=6, rounds_per_stage=4,
                    seed=seed, schedule=case["schedule"])
        for action in case["schedule"]["rounds"]:
            action["fork"] = False
    pairs = partition_pairs(seed)
    seen = set()
    origin = None
    for step in range(count):
        if mode == "interrupted":
            case["partition_secs"] = pairs[step % len(pairs)]
        while json.dumps(case, sort_keys=True) in seen:
            case["schedule"]["rounds"][origin["round"]]["delay_ms"] = rng.randrange(201)
        seen.add(json.dumps(case, sort_keys=True))
        folder = root / f"{step:03}"
        folder.mkdir(parents=True)
        source = folder / "case.json"
        source.write_text(json.dumps(case, indent=2))
        recording = folder / "recording.json"
        if replay(folder, "--record-trace", recording, source):
            key = triage.classify(folder)
            if key and key[0] in ("timeout", "divergence"):
                triage.reduce_unstable(folder, key, replay)
            else:
                archive(folder)
            return 1
        edges = transitions(json.loads(recording.read_text())["expected"])
        for index, edge in enumerate(edges):
            parents.setdefault(edge, (step, case, index))
        hits.update(edges)
        report = dict(seed=seed, origin=origin, transitions=edges, coverage=hits)
        (folder / "coverage.json").write_text(json.dumps(report, indent=2))
        print(f"step={step} transitions={len(hits)}", flush=True)
        # Mutating a rare edge may remove it. Charge selections too, so
        # the absent edge cannot monopolize all subsequent mutations.
        scores = hits + selected
        rare = min(scores.values())
        edge = rng.choice(sorted(key for key in hits if scores[key] == rare))
        selected[edge] += len(edges)
        parent, base, index = parents[edge]
        origin = dict(parent=parent, round=index, edge=edge)
        case = mutate(base, index, rng)
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, help="campaign artifact directory")
    parser.add_argument("--seed", type=int, default=7)
    parser.add_argument("--count", type=int, default=8)
    parser.add_argument("--promote", type=Path, metavar="CORPUS",
                        help="recheck pending reductions and export passing inputs")
    parser.add_argument("--mode", choices=["continuous", "interrupted"], default="interrupted")
    parser.add_argument("--combine", type=Path, metavar="RECORDING",
                        help="seed interrupted mode with upstream faults from a continuous recording")
    args = parser.parse_args()
    if args.combine and (args.mode != "interrupted" or args.promote):
        parser.error("--combine requires interrupted exploration")
    if args.promote:
        return promote(args.output.resolve(), args.promote.resolve())
    if not 1 <= args.count <= 100:
        parser.error("count must be between 1 and 100")
    if not 0 <= args.seed < 2**64:
        parser.error("expected a u64 seed")
    args.output.mkdir(parents=True)
    root = args.output.resolve()
    status = explore(root, args.seed, args.count, args.mode, args.combine)
    for scenario in ("late-backup", "protocol-checks"):
        if status:
            break
        folder = root / scenario
        folder.mkdir()
        source = folder / "case.json"
        source.write_text(json.dumps(dict(scenario=scenario, seed=args.seed)))
        status = replay(folder, "--record-trace", folder / "recording.json", source)
    campaign_report.summarize(root)
    return status


if __name__ == "__main__":
    sys.exit(main())
