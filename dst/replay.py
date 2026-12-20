"""Record a controlled Sync/Relay session or replay P2P cases."""

import argparse
import os
from pathlib import Path
import subprocess
import tempfile


def invoke(test, **settings):
    root = Path(__file__).resolve().parents[1]
    env = {k: v for k, v in os.environ.items() if not k.startswith("CKB_DST_") or k == "CKB_DST_FAILURE_DIR"}
    # Keep journals outside the temporary database tree, including when
    # the caller relies on the system temp directory for failure artifacts.
    failures = Path(env.get("CKB_DST_FAILURE_DIR", tempfile.gettempdir()))
    env["CKB_DST_FAILURE_DIR"] = str(failures.absolute())
    env.update(settings)
    if test == "standalone_runner_replays_saved_case":
        target = ["-p", "ckb-dst", "--test", "runner"]
        name = test
    else:
        target = ["-p", "ckb-sync", "--lib"]
        name = f"relayer::tests::turmoil::{test}"
    with tempfile.TemporaryDirectory() as scratch:
        env.update(TMPDIR=scratch, TMP=scratch, TEMP=scratch)
        result = subprocess.run(
            ["cargo", "test", *target, "--", "--exact", name,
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
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--trace", action="store_true",
                      help="compare two fresh runs of a protocol trace case")
    mode.add_argument("--record-trace", type=Path, metavar="OUTPUT.json",
                      help="save continuous or interrupted round inputs and checkpoints")
    mode.add_argument("--reproduce-trace", action="store_true",
                      help="verify both observations from a protocol trace failure")
    mode.add_argument("--promote-trace", type=Path, metavar="OUTPUT.json",
                      help="export a trace failure after two successful replay runs")
    mode.add_argument("--minimize-trace", type=Path, metavar="OUTPUT.json",
                      help="reduce optional trace inputs while preserving a panic")
    mode.add_argument("--runner", action="store_true",
                      help="rerun a standalone runner case and its original checks")
    mode.add_argument("--minimize-runner", type=Path, metavar="OUTPUT",
                      help="reduce a mixed fork or churn worker failure into a new directory")
    mode.add_argument("--reproduce-runner", action="store_true",
                      help="verify a saved runner failure and its checkpoints")
    mode.add_argument("--reproduce", action="store_true",
                      help="check a saved session failure in a fresh worker")
    mode.add_argument("--rerun", action="store_true",
                      help="repeat the original failed job, including the recording script")
    mode.add_argument("--promote", type=Path, metavar="OUTPUT.json",
                      help="verify and export a fixed session to a regression corpus")
    mode.add_argument("--minimize", type=Path, metavar="OUTPUT",
                      help="save a smaller, independently verified failure")
    mode.add_argument("--record", choices=["initial-link-hold",
                        "disconnect-before-announcement", "failed-send-retry",
                        "sync-block-retry", "sync-block-failover", "sync-block-download"])
    parser.add_argument("--seed", type=int, help="recording seed (default 7)")
    args = parser.parse_args()
    path = args.path.absolute()
    if args.record is None:
        if args.seed is not None:
            parser.error("replay reads its seed from the input")
        if not path.exists():
            parser.error(f"input does not exist: {path}")
        if args.trace or args.record_trace or args.reproduce_trace or args.minimize_trace or args.promote_trace:
            if not path.is_file() and not (args.trace and path.is_dir()):
                parser.error("expected a trace JSON file")
            settings = {"CKB_DST_TRACE_INPUT": str(path)}
            timeout = "CKB_DST_TRACE_TIMEOUT_SECS"
            if timeout in os.environ:
                settings[timeout] = os.environ[timeout]
            output = args.minimize_trace or args.promote_trace or args.record_trace
            if output:
                if output.exists():
                    parser.error("output already exists")
                if args.promote_trace and output.suffix != ".json":
                    parser.error("corpus cases must use a .json extension")
                key = "CKB_DST_TRACE_PROMOTE" if args.promote_trace else "CKB_DST_TRACE_MINIMIZE"
                if args.record_trace:
                    key = "CKB_DST_TRACE_RECORD"
                settings[key] = str(output.absolute())
            elif args.reproduce_trace:
                settings["CKB_DST_TRACE_REPRODUCE"] = "1"
            invoke("trace_case::replay_saved_trace", **settings)
            return
        if args.runner or args.reproduce_runner or args.minimize_runner:
            if path.is_dir():
                path = path / "runner.json"
            if not path.is_file():
                parser.error(f"missing runner input: {path}")
            settings = {"CKB_DST_RUNNER_CASE": str(path)}
            if args.reproduce_runner or args.minimize_runner:
                if path.name != "runner.json" or not (path.parent / "failure.txt").is_file():
                    parser.error(f"missing runner failure: {path.parent}")
                settings["CKB_DST_RUNNER_EXPECT_FAILURE"] = str(path.parent)
            if args.minimize_runner:
                if args.minimize_runner.exists():
                    parser.error("output already exists")
                settings["CKB_DST_RUNNER_MINIMIZE"] = str(args.minimize_runner.absolute())
            invoke("standalone_runner_replays_saved_case", **settings)
            return
        if args.reproduce or args.rerun or args.minimize or args.promote:
            if path.is_dir():
                path = path / "failure.json"
            if not path.is_file():
                parser.error(f"missing session failure: {path}")
            if args.promote:
                if args.promote.suffix != ".json":
                    parser.error("corpus cases must use a .json extension")
                publish(parser, args.promote.absolute(), "CKB_DST_PROMOTE",
                        CKB_DST_REPRODUCE=str(path))
                print(f"Verified regression case {args.promote}")
                return
            if args.minimize:
                publish(parser, args.minimize.absolute(), "CKB_DST_MINIMIZE",
                        CKB_DST_REPRODUCE=str(path))
                return
            invoke("replay::recorded_sync_relay_session_replays_in_new_process",
                   CKB_DST_REPRODUCE=str(path),
                   **({"CKB_DST_RERUN": "1"} if args.rerun else {}))
        else:
            invoke("explore::replay_regression_corpus", CKB_DST_REPLAY_ONLY=str(path))
        return
    seed = 7 if args.seed is None else args.seed
    if not 0 <= seed < 2**64:
        parser.error("seed must be a u64")
    publish(parser, path, "CKB_DST_RECORD_CASE", CKB_DST_REPLAY_SEED=str(seed),
            CKB_DST_REPLAY_SCENARIO=args.record)
    print(f"Recorded {args.record} seed={seed} to {path}")


def publish(parser, path, setting, **settings):
    if path.exists() or path.is_symlink():
        parser.error(f"refusing to replace {path}")
    if not path.parent.is_dir():
        parser.error(f"missing output directory: {path.parent}")
    # Publish the complete recording without overwriting a concurrent writer.
    with tempfile.TemporaryDirectory(dir=path.parent) as tmp:
        output = Path(tmp) / "session.json"
        settings[setting] = str(output)
        invoke("replay::recorded_sync_relay_session_replays_in_new_process", **settings)
        os.link(output, path)


if __name__ == "__main__":
    main()
