#!/usr/bin/env python3
"""Harness logic checks against a stand-in metten binary; no feeds, credentials or Rust build."""
import json
from pathlib import Path
import runpy
import tempfile
import unittest

HARNESS = runpy.run_path(str(Path(__file__).resolve().parents[1] / "scripts/strategy-loop-eval.py"))
QUARTER = 900_000
HOLDOUT_START = 7 * QUARTER

# Each candidate file states the [net, wins, losses] it "earns" in each window.
FAKE_METTEN = f'''#!/usr/bin/env python3
import json, sys
from pathlib import Path
if sys.argv[1] == "validate":
    try:
        assert json.loads(Path(sys.argv[2]).read_text())["format"] == 2
    except Exception:
        sys.exit("strategy validation failed:\\n$: bad file (invalid)")
    sys.exit(0)
tapes = [json.loads(p.read_text().splitlines()[0]) for p in sorted(Path(sys.argv[4]).glob("frames-*.jsonl"))]
times = [t["now_utc"] for t in tapes]
assert times == sorted(times), "tapes staged out of order"
window = "holdout" if times[0] >= {HOLDOUT_START} else "tuning"
rows = []
for path in sorted(Path(sys.argv[2]).glob("*.json")):
    net, wins, losses = json.loads(path.read_text())[window]
    rows.append(dict(strategy_file=str(path), settled_net_usd=net, max_drawdown_usd="0.10", full_fills=wins + losses,
        partial_fills=0, attempts=wins + losses + 1, wins=wins, losses=losses, unsettled_markets=0, win_rate_pct="50.00",
        total_fees_usd="0.01", skip_reasons=dict(b=2, a=2, c=1), error=None))
print(json.dumps(dict(recording=dict(files_read=len(tapes), frames_loaded=len(tapes), skipped_corrupt_lines=0,
    first_utc_ms=times[0], last_utc_ms=tapes[-1].get("last", times[-1])), strategies=rows)))
'''


class StrategyLoop(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory(prefix="metten-strategy-loop-test-")
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.binary = self.root / "metten"
        self.binary.write_text(FAKE_METTEN)
        self.binary.chmod(0o700)
        self.candidates = self.root / "candidates"
        self.tapes = self.root / "tapes"
        self.candidates.mkdir()
        self.tapes.mkdir()
        self.settings = self.candidates / "paper-settings.json"
        self.settings.write_text("{}")

    def tape(self, index, offset=0, **extra):
        # File names run opposite to recorded time, so name order would leak the future.
        frame = {"now_utc": index * QUARTER, "markets": [{"open_utc": index * QUARTER + offset}], **extra}
        path = self.tapes / f"frames-{99 - index:06}.jsonl"
        path.write_text(json.dumps(frame) + "\n")
        return path

    def candidate(self, name, tuning, holdout):
        (self.candidates / f"{name}.json").write_text(json.dumps({"format": 2, "tuning": tuning, "holdout": holdout}))

    def evaluate(self, **options):
        return HARNESS["evaluate"](self.binary, self.candidates, self.settings, self.tapes, **options)

    def test_split_uses_recorded_time_and_newest_tapes_are_holdout(self):
        expected = [self.tape(index) for index in range(10)]
        (self.tapes / "frames-000000.jsonl").write_text("truncated {\n")
        tuning, holdout, synthetic, flags = HARNESS["split_tapes"](self.tapes, 0.3)
        self.assertEqual((tuning, holdout), (expected[:7], expected[7:]))
        self.assertEqual(synthetic, [])
        self.assertIn("frames-000000.jsonl", flags[0])
        for fraction in (0.01, 0.99):
            tuning, holdout, *_ = HARNESS["split_tapes"](self.tapes, fraction)
            self.assertTrue(tuning and holdout)
        self.assertEqual(HARNESS["split_tapes"](expected[0], 0.3)[1], [])

    def test_verdicts_ranking_and_invalid_json(self):
        for index in range(10):
            self.tape(index)
        self.candidate("steady", ["1.00", 40, 30], ["0.50", 16, 14])
        self.candidate("best-tuning", ["2.00", 40, 30], ["0.10", 16, 14])
        self.candidate("overfit", ["9.00", 70, 0], ["-0.01", 10, 25])
        self.candidate("lucky", ["3.00", 40, 30], ["5.00", 29, 0])
        self.candidate("holdout-only", ["0.00", 30, 30], ["4.00", 30, 5])
        (self.candidates / "broken.json").write_text('{"format": 2,')
        board = self.evaluate()
        rows = {row["strategy"]: row for row in board["strategies"]}
        self.assertEqual([(row["strategy"], row["verdict"]) for row in board["strategies"]], [
            ("best-tuning.json", "KEEP"), ("steady.json", "KEEP"), ("overfit.json", "DISCARD"),
            ("lucky.json", "DISCARD"), ("holdout-only.json", "DISCARD"), ("broken.json", "DISCARD")])
        self.assertEqual(rows["overfit.json"]["reasons"], ["holdout net not positive"])
        self.assertIn("low sample: 29", rows["lucky.json"]["reasons"][0])
        self.assertEqual(rows["holdout-only.json"]["reasons"], ["tuning net not positive"])
        self.assertIn("rejected by metten validate: $: bad file", rows["broken.json"]["reasons"][0])
        self.assertIsNone(rows["broken.json"]["tuning"])
        self.assertEqual(rows["steady.json"]["holdout"]["top_skip_reason"], "a")
        self.assertEqual(board, self.evaluate())
        self.assertIn("| 1 | best-tuning.json | KEEP | 2.00 | 0.10 |", HARNESS["markdown"](board))

    def test_tuning_only_never_opens_the_holdout(self):
        for index in range(10):
            self.tape(index)
        self.candidate("steady", ["1.00", 40, 30], ["0.50", 16, 14])
        board = self.evaluate(tuning_only=True)
        self.assertEqual(list(board["windows"]), ["tuning"])
        self.assertEqual((board["strategies"][0]["verdict"], board["strategies"][0]["holdout"]), ("UNGRADED", None))

    def test_synthetic_or_missing_holdout_cannot_be_kept(self):
        self.candidate("steady", ["1.00", 40, 30], ["0.50", 16, 14])
        self.tape(0)
        self.assertEqual(self.evaluate()["strategies"][0]["reasons"], ["no holdout tape"])
        self.tape(8, offset=2000)
        board = self.evaluate()
        self.assertEqual(board["strategies"][0]["reasons"], ["synthetic tape"])
        self.assertIn("SYNTHETIC", board["flags"][0])

    def test_overlapping_windows_are_refused(self):
        self.candidate("steady", ["1.00", 40, 30], ["0.50", 16, 14])
        self.tape(0, last=9 * QUARTER)
        self.tape(8)
        with self.assertRaisesRegex(ValueError, "overlap"):
            self.evaluate()


if __name__ == "__main__":
    unittest.main()
