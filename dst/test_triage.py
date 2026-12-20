import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import guided
import report
import triage


class CampaignTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.case = json.loads(guided.BASE.read_text())["case"]
        (self.root / "case.json").write_text(json.dumps(self.case))

    def test_timeout_reduction_requires_same_phase(self):
        def repeat(folder, mode, source):
            action = json.loads(source.read_text())["schedule"]["rounds"][1]
            phase = "resume" if action["failover"] else "interrupt"
            (folder / "timeout.txt").write_text(phase + " verified round=5")
            return 1

        repeat(self.root, "--trace", self.root / "case.json")
        triage.reduce_unstable(self.root, triage.classify(self.root), repeat)
        result = json.loads((self.root / "diagnostic.json").read_text())
        self.assertTrue(result["schedule"]["rounds"][1]["failover"])
        self.assertFalse(any(a["delay_ms"] for a in result["schedule"]["rounds"]))
        self.assertFalse((self.root / "pending.json").exists())

    def test_divergence_order_and_transient_success(self):
        def write(folder, reverse):
            pair = [dict(journal=f"verified round=4 pool={n}", panic=None) for n in [1, 2]]
            path = folder / "p2p-trace-test"
            path.mkdir()
            (path / "failure.json").write_text(json.dumps(dict(
                attempts=pair[::-1] if reverse else pair)))

        write(self.root, False)
        other = self.root / "other"
        other.mkdir()
        (other / "case.json").write_text(json.dumps(self.case))
        write(other, True)
        key = triage.signature(self.root)
        self.assertEqual(key, triage.signature(other))
        self.assertEqual(key[-1], ["pool"])
        self.assertEqual(len(report.summarize(self.root)["failure_groups"]), 1)
        triage.reduce_unstable(self.root, key, lambda *_: 0)
        self.assertFalse((self.root / "diagnostic.json").exists())

    def test_divergence_in_later_session(self):
        path = self.root / "p2p-trace-test"
        path.mkdir()
        attempts = [dict(journal=f"verified round=4 sessions=[SessionId(1), SessionId({n})] pool=1",
                         panic=None) for n in [2, 3]]
        (path / "failure.json").write_text(json.dumps(dict(attempts=attempts)))
        self.assertEqual(triage.signature(self.root)[-1], ["sessions"])

    def test_missing_checkpoint_cannot_be_reduced(self):
        (self.root / "timeout.txt").write_text("resume unknown")
        with patch.object(guided, "replay") as replay:
            triage.reduce_unstable(self.root, triage.classify(self.root), replay)
            replay.assert_not_called()

    def test_late_backup_report(self):
        recording = dict(case=dict(scenario="late-backup", seed=7),
                         expected="stalled tip=0 empty=69 elapsed=2000s\nrecovered tip=3")
        (self.root / "recording.json").write_text(json.dumps(recording))
        stats = report.summarize(self.root)
        self.assertEqual(stats["verified"]["GetHeaders: empty reply followed by retry"], 69)
        self.assertEqual(stats["distinct_edges"], 0)

    def test_one_hundred_distinct_inputs(self):
        cases = set()

        def record(folder, mode, output, source):
            cases.add(source.read_text())
            output.write_bytes(guided.BASE.read_bytes())
            return 0

        with patch.object(guided, "replay", record), patch("builtins.print"):
            guided.explore(self.root, 7, 100)
        self.assertEqual(len(cases), 100)
        stats = report.summarize(self.root)
        self.assertEqual(sum(stats["edges"].values()), 800)
        self.assertEqual(stats["recordings"], 100)


if __name__ == "__main__":
    unittest.main()
