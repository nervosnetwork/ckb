"""Exercise the public P2P replay command across fresh processes."""

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch


DRIVER = Path(__file__).with_name("replay.py").resolve()
FIXTURES = DRIVER.parents[1] / "sync/src/relayer/tests/fixtures"


class ReplayCommandTest(unittest.TestCase):
    def invoke(self, cwd, *args, failure=None):
        env = os.environ.copy()
        env.update(TMPDIR=cwd, TMP=cwd, TEMP=cwd)
        # Send unexpected failures to the CI artifact directory.
        if failure is not None or "CKB_DST_FAILURE_DIR" not in env:
            env["CKB_DST_FAILURE_DIR"] = str(Path(cwd) / "failures")
        result = subprocess.run(
            [sys.executable, DRIVER, *args],
            cwd=cwd, env=env,
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
        )
        if failure is None:
            self.assertEqual(result.returncode, 0, result.stdout)
        else:
            self.assertNotEqual(result.returncode, 0, result.stdout)
            self.assertIn(failure, result.stdout)
        return result.stdout

    def test_recorded_round_inputs_and_checkpoints(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "case.json"
            saved = Path(tmp) / "recording.json"
            path.write_text(json.dumps(dict(scenario="continuous", seed=7,
                                            rounds_per_stage=1, nodes=4)))
            self.invoke(tmp, path, "--record-trace", saved)
            self.invoke(tmp, path, "--record-trace", saved, failure="already exists")
            recording = json.loads(saved.read_text())
            schedule = recording["case"]["schedule"]
            self.assertEqual(schedule["version"], 1)
            self.assertEqual(len(schedule["rounds"]), 2)
            self.invoke(tmp, saved, "--trace")
            recording["expected"] += "unexpected"
            saved.write_text(json.dumps(recording))
            self.invoke(tmp, saved, "--trace", failure="recorded checkpoints changed")

    def test_continuous_trace_bounds(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "continuous.json"
            case = dict(scenario="continuous", seed=7, rounds_per_stage=1)
            path.write_text(json.dumps(case))
            with patch.dict(os.environ, CKB_DST_TRACE_TIMEOUT_SECS="0"):
                self.invoke(tmp, path, "--trace", failure="integer from 30 to 300 seconds")
            for nodes in [2, 11]:
                path.write_text(json.dumps(dict(case, nodes=nodes)))
                self.invoke(tmp, path, "--trace", failure="3..=10")

    def test_trace_failure_round_trip(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "case.json"
            path.write_text(json.dumps(dict(scenario="failover", seed=7,
                                            delay_ms=100, drop_backup=True, sync_first=True)))
            self.invoke(tmp, path, "--trace", failure="trace failure saved")
            saved, = (Path(tmp) / "failures").glob("p2p-trace-*/failure.json")
            self.assertEqual(json.loads(saved.with_name("case.json").read_text()),
                             json.loads(path.read_text()))
            rejected = Path(tmp) / "still-failing.json"
            self.invoke(tmp, saved, "--promote-trace", rejected, failure="trace failure saved")
            self.assertFalse(rejected.exists())
            reduced = Path(tmp) / "reduced.json"
            self.invoke(tmp, saved, "--minimize-trace", reduced)
            result = json.loads(reduced.read_text())
            self.assertEqual(result["case"], dict(scenario="failover", seed=7,
                                                  delay_ms=0, drop_backup=True))
            self.assertIn("pending hash", result["attempts"][0]["panic"])
            self.invoke(tmp, reduced, "--reproduce-trace")
            result["attempts"][0]["journal"] += "changed"
            path.write_text(json.dumps(result))
            self.invoke(tmp, path, "--reproduce-trace", failure="failure changed")

    def test_promote_trace_after_recovery(self):
        with tempfile.TemporaryDirectory() as tmp:
            # A historical failure for an input that passes on the current build.
            case = json.loads((FIXTURES / "traces/reconnect-at-capacity.json").read_text())
            old = dict(journal="seed=19 UnknownParents disconnect=true\n", panic="old failure")
            failure = Path(tmp) / "failure.json"
            failure.write_text(json.dumps(dict(case=case, attempts=[old, old])))
            corpus = Path(tmp) / "corpus"
            corpus.mkdir()
            output = corpus / "parents.json"
            self.invoke(tmp, corpus, "--trace", failure="empty trace corpus")
            self.invoke(tmp, failure, "--promote-trace", output)
            self.assertEqual(json.loads(output.read_text()), case)
            self.invoke(tmp, failure, "--promote-trace", output, failure="output already exists")
            self.invoke(tmp, corpus, "--trace")

    def test_corpus_reclaims_temporary_databases(self):
        with tempfile.TemporaryDirectory() as tmp:
            self.invoke(tmp, FIXTURES / "corpus" / "sync-churn-middle-block.json")
            self.assertEqual(list(Path(tmp).rglob("CURRENT")), [])

    def test_runner_failure_round_trip(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "runner input.json"
            case = dict(version=1, seed=19, height=100, fault="multi-peer-churn", workload="relay")
            path.write_text(json.dumps(case))
            reason = "require height below 100"
            self.invoke(tmp, "--runner", path, failure=reason)
            failures = Path(tmp) / "failures"
            saved, = failures.glob("runner-*")
            self.assertEqual(json.loads((saved / "runner.json").read_bytes()), case)
            self.assertIn(reason, (saved / "failure.txt").read_text())
            self.assertIn(reason, (saved / "1.stderr").read_text())
            self.assertTrue((saved / "1.stdout").is_file())
            self.invoke(tmp, "--runner", saved, failure=reason)
            self.assertEqual(len(list(failures.glob("runner-*"))), 2)
            case["height"] = 12
            path.write_text(json.dumps(case))
            output = self.invoke(tmp, "--runner", path)
            self.assertIn("Replaying runner seed=19 height=12 fault=multi-peer-churn", output)
            self.assertEqual(len(list(failures.glob("runner-*"))), 2)
            path.write_text(json.dumps(dict(case, version=2)))
            self.invoke(tmp, "--runner", path, failure="unsupported runner case version")
            path.write_text(json.dumps(dict(case, extra=True)))
            self.invoke(tmp, "--runner", path, failure="invalid runner case")

    def test_runner_failure_signature(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "runner.json"
            case = dict(version=1, seed=19, height=100, fault="multi-peer-churn", workload="relay")
            path.write_text(json.dumps(case))
            self.invoke(tmp, "--runner", path, failure="require height below 100")
            saved, = (Path(tmp) / "failures").glob("runner-*")
            reason = saved / "failure.txt"
            original = reason.read_bytes()
            output = Path(tmp) / "reduced"
            self.invoke(tmp, "--minimize-runner", output, saved,
                        failure="need a worker error with a recorded schedule")
            self.assertFalse(output.exists())
            self.invoke(tmp, "--minimize-runner", saved, saved, failure="output already exists")
            self.assertIn("Reproduced runner failure", self.invoke(tmp, "--reproduce-runner", saved))
            self.assertEqual(reason.read_bytes(), original)
            stderr = (saved / "1.stderr").read_bytes()
            with (saved / "1.stderr").open("a") as log:
                log.write("\nDST_CHECKPOINT sources-ready peers=2\n")
            self.invoke(tmp, "--reproduce-runner", saved / "runner.json", failure="different runner failure")
            # A different real runner error, then a successful recovery.
            (saved / "1.stderr").write_bytes(stderr)
            case["height"] = 3
            (saved / "runner.json").write_text(json.dumps(case))
            self.invoke(tmp, "--reproduce-runner", saved, failure="different runner failure")
            case["height"] = 12
            (saved / "runner.json").write_text(json.dumps(case))
            self.invoke(tmp, "--reproduce-runner", saved, failure="not reproduced: runner completed")
            self.invoke(tmp, "--reproduce-runner", tmp, failure="missing runner failure")

    def test_sync_download_and_failover(self):
        with tempfile.TemporaryDirectory() as tmp:
            for scenario in ("sync-block-download", "sync-block-failover"):
                path = Path(tmp) / f"{scenario}.json"
                self.invoke(tmp, path, "--record", scenario, "--seed", "19")
                self.invoke(tmp, path)
                actions = json.loads(path.read_bytes())["actions"]
                final = actions[-1]["SyncCheckpoint"]
                self.assertEqual((final["tip"], final["best_header"], final["inflight"]),
                                 (3, 3, []))
                peers = [a["Outgoing"]["peer"] for a in actions if "Outgoing" in a]
                if scenario == "sync-block-download":
                    self.assertEqual(peers, [0, 0])
                    continue
                self.assertEqual(peers, [0, 1, 0, 1])
                i = next(i for i, a in enumerate(actions) if "Disconnected" in a)
                self.assertEqual(actions[i]["Disconnected"]["peer"], 0)
                self.assertEqual(actions[i-1]["SyncCheckpoint"]["inflight"],
                                 [[2, 0, 2000], [3, 0, 2000]])
                self.assertEqual(actions[i+1]["SyncCheckpoint"]["inflight"], [])
                remaining = actions[i+1]["SyncCheckpoint"]["headers"]["peers"]
                self.assertEqual([peer["peer"] for peer in remaining], [1])
                self.assertEqual(remaining[0]["best_known"], 3)
                self.assertEqual(actions[i+4]["SyncCheckpoint"]["inflight"],
                                 [[2, 1, 2030], [3, 1, 2030]])
                again = Path(tmp) / "repeat.json"
                self.invoke(tmp, again, "--record", scenario, "--seed", "19")
                self.assertTrue(again.read_bytes() == path.read_bytes(), "failover drift")

    def test_interrupted_sync_recording(self):
        with tempfile.TemporaryDirectory() as tmp:
            scenario = "sync-block-failover"
            path = Path(tmp) / "session.json"
            self.invoke(tmp, path, "--record", scenario)
            session = json.loads(path.read_bytes())
            actions = session["actions"]
            i = next(i for i, a in enumerate(actions) if "Disconnected" in a)
            # A time absent from the script proves the worker used the journal.
            actions[i]["Disconnected"]["at_ns"] -= 1_000_000
            actions[i+1]["SyncCheckpoint"]["at_ns"] -= 1_000_000
            for entry in actions[i+1]["SyncCheckpoint"]["headers"]["getheaders"]:
                entry[2] += 1
            failure = {"version": 1, "reason": "timeout",
                       "job": {"record": {"seed": 7, "scenario": scenario}}}
            artifact = Path(tmp) / "failure.json"
            for end in (i, i+3, i+4):
                failure["actions"] = actions[:end+1]
                artifact.write_text(json.dumps(failure), encoding="utf-8")
                self.invoke(tmp, artifact, "--reproduce", failure="saved prefix completed")
            self.invoke(tmp, artifact, "--rerun", failure="not reproduced: session completed")
            failure["actions"][-1]["SyncCheckpoint"]["inflight"].clear()
            artifact.write_text(json.dumps(failure), encoding="utf-8")
            self.invoke(tmp, artifact, "--reproduce", failure="different failure")
            session["actions"] = actions[:i+1]
            session["actions"][-1]["Disconnected"]["at_ns"] += 1_000_000
            path.write_text(json.dumps(session), encoding="utf-8")
            self.invoke(tmp, path, failure="missing action")

    def test_sync_block_retry(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "block.json"
            self.invoke(tmp, path, "--record", "sync-block-retry")
            self.invoke(tmp, path)
            case = json.loads(path.read_bytes())
            states = [a["SyncCheckpoint"] for a in case["actions"] if "SyncCheckpoint" in a]
            self.assertEqual(states[-1]["tip"], 3)
            self.assertEqual(states[-1]["inflight"], [])
            self.assertEqual(case["version"], 5)
            self.assertEqual(states[1]["headers"]["peers"][0]["phase"], "started")
            cooldown = states[1]["headers"]["getheaders"][0]
            self.assertEqual(cooldown[2], 15_000)
            cooldown[2] -= 1
            path.write_text(json.dumps(case), encoding="utf-8")
            self.invoke(tmp, path, failure="headers.getheaders[0][2]: expected 14999, observed 15000")
            cooldown[2] += 1
            case["version"] = 4
            for state in states:
                del state["headers"]
            path.write_text(json.dumps(case), encoding="utf-8")
            self.invoke(tmp, path)
            before, after = states[-4:-2]
            self.assertEqual(before["inflight"], [[3, 0, 2000]])
            self.assertEqual(after["inflight"], [[3, 0, 32001]])
            after["inflight"][0][2] -= 1
            path.write_text(json.dumps(case), encoding="utf-8")
            self.invoke(tmp, path, failure="inflight[0][2]: expected 32000, observed 32001")
            after["inflight"][0][2] += 1
            outgoing = [a["Outgoing"] for a in case["actions"] if "Outgoing" in a]
            self.assertEqual(len(outgoing), 3)
            outgoing[-1]["bytes"][0] ^= 1
            path.write_text(json.dumps(case), encoding="utf-8")
            self.invoke(tmp, path, failure="first differing byte 0")

    def test_promote_fixed_session(self):
        with tempfile.TemporaryDirectory() as tmp:
            corpus = Path(tmp) / "corpus"
            corpus.mkdir()
            original = Path(tmp) / "recording.json"
            scenario = "disconnect-before-announcement"
            self.invoke(tmp, original, "--record", scenario)
            case = json.loads(original.read_bytes())
            environment = case["environment"]
            self.assertIn("rustc", environment["rustc"])
            self.assertTrue(environment["lock_hash"])
            self.assertIn("turmoil", environment["dependencies"])
            old_revision = environment["revision"]
            environment["revision"] = "other-revision"
            original.write_text(json.dumps(case), encoding="utf-8")
            self.assertIn("DST environment changed", self.invoke(tmp, original))
            environment["revision"] = old_revision
            del case["kind"]
            failure = {"version": 1, "reason": "timeout", "actions": case["actions"][:3]}
            artifact = Path(tmp) / "failure.json"
            for mode, job in (("record", {"seed": 7, "scenario": scenario}), ("replay", case)):
                failure["job"] = {mode: job}
                artifact.write_text(json.dumps(failure), encoding="utf-8")
                path = corpus / f"{mode}.json"
                self.invoke(tmp, artifact, "--promote", path)
                self.assertEqual(json.loads(path.read_bytes()), {"kind": "session", **case})
            self.invoke(tmp, corpus)
            failure = json.loads(artifact.read_bytes())
            failure["actions"][0]["Connected"]["peer"] = 100
            artifact.write_text(json.dumps(failure), encoding="utf-8")
            rejected = corpus / "drift.json"
            self.invoke(tmp, artifact, "--promote", rejected, failure="session diverged")
            self.assertFalse(rejected.exists())

    def test_minimize_failure(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "input.json"
            case = json.loads((FIXTURES / "sync-relay-disconnect-seed7.json").read_bytes())
            case["actions"].insert(2, case["actions"][0])
            path.write_text(json.dumps(case), encoding="utf-8")
            self.invoke(tmp, path, failure="invalid replay action order")
            artifact, = Path(tmp).glob("failures/session-*/failure.json")
            rejected = Path(tmp) / "still-failing.json"
            self.invoke(tmp, artifact, "--promote", rejected, failure="invalid replay action order")
            self.assertFalse(rejected.exists())
            original = artifact.read_bytes()
            reduced = Path(tmp) / "short.json"
            self.invoke(tmp, artifact, "--minimize", reduced)
            self.assertEqual(artifact.read_bytes(), original)
            result = json.loads(reduced.read_bytes())
            self.assertEqual(result["actions"], [case["actions"][0]] * 2)
            self.assertEqual(result["job"]["replay"]["actions"], result["actions"])
            self.invoke(tmp, reduced, "--reproduce")
            self.invoke(tmp, artifact, "--minimize", artifact, failure="refusing to replace")
            output = Path(tmp) / "unchanged.json"
            self.invoke(tmp, reduced, "--minimize", output, failure="no smaller reproducing")
            self.assertFalse(output.exists())

    def test_session_round_trip(self):
        with tempfile.TemporaryDirectory() as tmp:
            corpus = Path(tmp) / "saved sessions"
            corpus.mkdir()
            first = corpus / "first.json"
            second = corpus / "second.json"
            scenario = "disconnect-before-announcement"
            record = ["--record", scenario, "--seed", "19"]
            for path in (first, second):
                self.invoke(tmp, path.relative_to(tmp), *record)
            self.assertTrue(first.read_bytes() == second.read_bytes(), "recordings differ")
            self.invoke(tmp, first, *record, failure="refusing to replace")
            output = self.invoke(tmp, corpus)
            self.assertIn(f"replaying {first}", output)
            self.assertIn(f"replaying {second}", output)
            self.invoke(tmp, FIXTURES / "sync-relay-disconnect-seed7.json")

            case = json.loads(first.read_bytes())
            self.assertEqual((case["kind"], case["scenario"], case["seed"]),
                             ("session", scenario, 19))
            index, message = next(
                (i, event["Outgoing"]) for i, event in enumerate(case["actions"])
                if "Outgoing" in event
            )
            message["bytes"][-1] ^= 1
            self.assertFalse(list(Path(tmp).glob("failures/session-*")))
            second.write_text(json.dumps(case), encoding="utf-8")
            output = self.invoke(
                tmp, corpus, failure=f"scenario={scenario} seed=19 action {index} at "
            )
            self.assertIn(f"first differing byte {len(message['bytes']) - 1}:", output)

            artifact, = Path(tmp).glob("failures/session-*/failure.json")
            failure = json.loads(artifact.read_bytes())
            context = artifact.with_name("context.log").read_text()
            self.assertIn(f"> {index} @ {message['at_ns']}ns Outgoing peer={message['peer']}", context)
            self.assertIn(f"  {index+1} @ ", context)
            self.assertNotIn(str(message["bytes"]), context)
            self.assertEqual(failure["environment"], case["environment"])
            self.assertEqual(failure["actions"], case["actions"][:index + 1])
            second.unlink()
            self.assertIn("matching failure", self.invoke(tmp, artifact, "--reproduce"))
            panic = failure["reason"]["panic"]
            message = panic["message"]
            panic["message"] = "different panic"
            artifact.write_text(json.dumps(failure), encoding="utf-8")
            self.invoke(tmp, artifact, "--reproduce", failure="different failure: expected Panic")
            panic["message"] = message
            failure["actions"].pop()
            artifact.write_text(json.dumps(failure), encoding="utf-8")
            self.invoke(tmp, artifact.parent, "--reproduce", failure="first divergent action")
            failure["job"]["replay"]["actions"][index]["Outgoing"]["bytes"][-1] ^= 1
            artifact.write_text(json.dumps(failure), encoding="utf-8")
            self.invoke(tmp, artifact, "--reproduce", failure="not reproduced: session completed")


if __name__ == "__main__":
    unittest.main()
