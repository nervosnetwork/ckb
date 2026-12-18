"""Record a controlled Sync/Relay session or replay P2P cases."""

import argparse
import os
from pathlib import Path
import subprocess
import tempfile


def invoke(test, **settings):
    root = Path(__file__).resolve().parents[1]
    env = {k: v for k, v in os.environ.items() if not k.startswith("CKB_DST_") or k == "CKB_DST_FAILURE_DIR"}
    env.update(settings)
    name = f"relayer::tests::turmoil::{test}"
    result = subprocess.run(
        ["cargo", "test", "-p", "ckb-sync", "--lib", "--", "--exact", name,
         "--nocapture", "--color", "never"],
        cwd=root, env=env, text=True, stdout=subprocess.PIPE,
    )
    print(result.stdout, end="")
    if result.returncode:
        raise SystemExit(result.returncode)
    if "test result: ok. 1 passed;" not in result.stdout:
        raise SystemExit(f"Replay driver did not run: {name}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("path", type=Path, help="case file or corpus directory")
    parser.add_argument("--record", choices=["initial-link-hold",
                        "disconnect-before-announcement", "failed-send-retry"])
    parser.add_argument("--seed", type=int, help="recording seed (default 7)")
    args = parser.parse_args()
    path = args.path.absolute()
    if args.record is None:
        if args.seed is not None:
            parser.error("replay reads its seed from the input")
        if not path.exists():
            parser.error(f"input does not exist: {path}")
        invoke("explore::replay_regression_corpus", CKB_DST_REPLAY_ONLY=str(path))
        return
    seed = 7 if args.seed is None else args.seed
    if not 0 <= seed < 2**64:
        parser.error("seed must be a u64")
    if path.exists() or path.is_symlink():
        parser.error(f"refusing to replace {path}")
    if not path.parent.is_dir():
        parser.error(f"missing output directory: {path.parent}")
    # Publish the complete recording without overwriting a concurrent writer.
    with tempfile.TemporaryDirectory(dir=path.parent) as tmp:
        output = Path(tmp) / "session.json"
        invoke("replay::recorded_sync_relay_session_replays_in_new_process",
               CKB_DST_RECORD_CASE=str(output), CKB_DST_REPLAY_SEED=str(seed),
               CKB_DST_REPLAY_SCENARIO=args.record)
        os.link(output, path)
    print(f"Recorded {args.record} seed={seed} to {path}")


if __name__ == "__main__":
    main()
