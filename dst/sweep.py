"""Run bounded batches of Sync and Relay fault schedules."""

import argparse
import os
from pathlib import Path
import subprocess
import sys
import tempfile


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--first", type=int, default=0)
    parser.add_argument("--count", type=int, default=128)
    args = parser.parse_args()
    end = args.first + args.count
    if args.first < 0 or args.count < 1 or end > 2**64:
        parser.error("expected a nonempty range of u64 seeds")
    root = Path(__file__).resolve().parents[1]
    env = os.environ.copy()
    env.pop("CKB_DST_RELAY_CASE", None)
    env.pop("CKB_DST_SYNC_WORKER_CASE", None)
    failures = Path(env.get("CKB_DST_FAILURE_DIR", root / "target/dst-failures")).resolve()
    failures.mkdir(parents=True, exist_ok=True)
    env["CKB_DST_FAILURE_DIR"] = str(failures)
    failed = False
    with (failures / f"sweep-{args.first}.txt").open("w") as log:
        for first in range(args.first, end, 8):
            seeds = ",".join(map(str, range(first, min(first + 8, end))))
            print(f"CKB_DST_SEEDS={seeds}", flush=True)
            print(f"started {seeds}", file=log, flush=True)
            env["CKB_DST_SEEDS"] = seeds
            command = [
                "cargo", "test", "-p", "ckb-sync", "--lib", "--",
                "--test-threads=1", "--color", "never", "--exact",
                "relayer::tests::turmoil::explore::seeded_sync_faults",
                "relayer::tests::turmoil::explore::seeded_relay_faults",
            ]
            with tempfile.TemporaryDirectory() as scratch:
                env.update(TMPDIR=scratch, TMP=scratch, TEMP=scratch)
                result = subprocess.run(command, cwd=root, env=env, text=True,
                                        stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
            print(result.stdout, flush=True)
            if result.returncode or "test result: ok. 2 passed;" not in result.stdout:
                failed = True
                print(f"failed {seeds}", file=log, flush=True)
                (failures / f"batch-{first}.log").write_text(result.stdout)
                if "test result: FAILED" not in result.stdout:
                    break
            else:
                print(f"passed {seeds}", file=log, flush=True)
    return int(failed)


if __name__ == "__main__":
    sys.exit(main())
