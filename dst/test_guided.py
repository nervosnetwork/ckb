"""Check guided exploration and the boundary between pending and passing cases."""

import json
from pathlib import Path
import random
import tempfile
import unittest
from unittest.mock import patch

import guided


class GuidedTests(unittest.TestCase):
    def test_feedback(self):
        recording = json.loads(guided.BASE.read_text())
        journal = recording["expected"]
        edges = guided.transitions(journal)
        self.assertTrue(edges[4].startswith("restart ->"))
        self.assertIn("reconnected/partitioned-fork", edges[2])
        self.assertEqual(edges, guided.transitions(journal.replace("seed=19", "seed=42")))
        with self.assertRaises(ValueError):
            guided.transitions(journal.replace("verified round=2", "verified round=5"))
        original = recording["case"]
        for i in range(8):
            child = guided.mutate(original, i, random.Random(7))
            action = child["schedule"]["rounds"][i]
            self.assertNotEqual(action["failover"], original["schedule"]["rounds"][i]["failover"])
            if action["fork"]:
                self.assertIn({"reannounce": {"reconnect": True}}, action["downstream"])

    def test_selection_spreads_across_rare_edges(self):
        def record(folder, mode, output, source):
            recording = json.loads(guided.BASE.read_text())
            if json.loads(source.read_text())["schedule"]["rounds"][3]["failover"] is False:
                recording["expected"] = recording["expected"].replace(
                    "round=3 owner=SessionId(7)", "round=3 owner=SessionId(6)")
            output.write_text(json.dumps(recording))
            return 0

        with tempfile.TemporaryDirectory() as tmp, patch.object(guided, "replay", record):
            root = Path(tmp)
            self.assertEqual(guided.explore(root, 7, 5), 0)
            reports = [json.loads(path.read_text())
                       for path in sorted(root.glob("*/coverage.json"))]
            choices = [report["origin"]["edge"] for report in reports[1:]]
            self.assertEqual(len(set(choices)), 4)
            self.assertEqual(reports[0]["coverage"][choices[0]], 1)
            self.assertEqual(reports[2]["origin"]["parent"], 1)
            self.assertGreater(len({r["origin"]["round"] for r in reports[1:]}), 1)

    def test_divergence_stays_out_of_corpus(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(guided, "replay") as replay:
            folder = Path(tmp)
            failure = folder / "p2p-trace-0" / "failure.json"
            failure.parent.mkdir()
            failure.write_text(json.dumps(dict(attempts=[dict(panic="a"), dict(panic="b")])))
            guided.archive(folder)
            replay.assert_not_called()

    def test_failure_to_corpus(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            folder = root / "000"
            folder.mkdir()
            source = folder / "case.json"
            source.write_text(json.dumps(dict(scenario="failover", seed=7, delay_ms=100,
                                              drop_backup=True, sync_first=True)))
            self.assertNotEqual(guided.replay(folder, "--trace", source), 0)
            guided.archive(folder)
            pending, = folder.glob("p2p-trace-*/pending.json")
            reduced = json.loads(pending.read_text())
            self.assertEqual(reduced["case"]["delay_ms"], 0)
            corpus = root / "corpus"
            self.assertNotEqual(guided.promote(root, corpus), 0)
            self.assertEqual(list(corpus.iterdir()), [])
            # Stand in for a historical failure now passing on this build.
            case = json.loads(guided.BASE.with_name("reconnect-at-capacity.json").read_text())
            reduced["case"] = case
            pending.write_text(json.dumps(reduced))
            self.assertEqual(guided.promote(root, corpus), 0)
            self.assertEqual(guided.promote(root, corpus), 0)
            output, = corpus.iterdir()
            self.assertEqual(json.loads(output.read_text()), case)


if __name__ == "__main__":
    unittest.main()
