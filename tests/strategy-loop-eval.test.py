#!/usr/bin/env python3
"""Harness logic checks against a stand-in metten binary; no feeds, credentials or Rust build."""
import gzip
import json
from pathlib import Path
import runpy
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts/strategy-loop-eval.py"
REAL_METTEN = ROOT / "target/release/metten"
HARNESS = runpy.run_path(str(SCRIPT))
QUARTER = 900_000
HOLDOUT_START = 7 * QUARTER

# Each candidate file states the [cash change, wins, losses, unsettled] it "earns" in each window.
# settled_net_usd is always rosy, because the harness must not trust it.
FAKE_METTEN = f'''#!/usr/bin/env python3
import json, sys
from decimal import Decimal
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
    net, wins, losses, unsettled = (json.loads(path.read_text())[window] + [0])[:4]
    error = json.loads(path.read_text()).get("error")
    rows.append(dict(error=error, strategy_file=str(path), starting_balance_usd="100.00", ending_cash_usd=str(100 + Decimal(net)),
        settled_net_usd="999.00", max_drawdown_usd="0.10", full_fills=wins + losses + unsettled,
        partial_fills=0, attempts=wins + losses + unsettled + 1, wins=wins, losses=losses, unsettled_markets=unsettled, win_rate_pct="50.00",
        total_fees_usd="0.01", skip_reasons=dict(b=2, a=2, c=1)))
failed = all(row["error"] for row in rows)
print(json.dumps(dict(recording=dict(files_read=len(tapes) - tapes[0].get("lost", 0), frames_loaded=len(tapes), skipped_corrupt_lines=tapes[0].get("corrupt", 0),
    first_utc_ms=times[0], last_utc_ms=times[-1]), strategies=rows)))
sys.exit(1 if failed else 0)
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

    def tape(self, index, offset=0, last=None, **extra):
        # File names run opposite to recorded time, so name order would leak the future.
        frame = {"now_utc": index * QUARTER, "markets": [{"open_utc": index * QUARTER + offset}], **extra}
        path = self.tapes / f"frames-{99 - index:06}.jsonl"
        later = {"now_utc": last or index * QUARTER, "markets": []}
        path.write_text(json.dumps(frame) + "\n" + json.dumps(later) + "\n")
        return path

    def candidate(self, name, tuning, holdout, **extra):
        (self.candidates / f"{name}.json").write_text(
            json.dumps({"format": 2, "tuning": tuning, "holdout": holdout, **extra}))

    def evaluate(self, **options):
        # Each call grades a fresh round; the single opening has its own test.
        (self.tapes / "holdout-opened.txt").unlink(missing_ok=True)
        return HARNESS["evaluate"](self.binary, self.candidates, self.settings, self.tapes, **options)

    def test_split_uses_recorded_time_and_newest_tapes_are_holdout(self):
        expected = [self.tape(index) for index in range(10)]
        (self.tapes / "frames-000000.jsonl").write_text('truncated {\n{"now_utc": "1", "markets": []}\n' + "[" * 200_000)
        tuning, holdout, synthetic, flags = HARNESS["split_tapes"](self.tapes)
        self.assertEqual((tuning, holdout), (expected[:7], expected[7:]))
        self.assertEqual(synthetic, [])
        self.assertIn("frames-000000.jsonl", flags[0])
        self.assertEqual(HARNESS["split_tapes"](expected[0])[1], [])

    def test_compressed_tapes_are_timed_like_plain_ones(self):
        plain = [self.tape(index) for index in range(3)]
        lines = [{"v": 1, "now_utc": 3 * QUARTER, "markets": [{"open_utc": 3 * QUARTER}]},
                 {"v": 3, "n": 40}, {"v": 3, "n": 7, "markets": [{"open_utc": 4 * QUARTER}]}]
        packed = gzip.compress("".join(json.dumps(line) + "\n" for line in lines).encode())
        whole, cut = self.tapes / "frames-000001.jsonl.gz", self.root / "cut.jsonl.gz"
        whole.write_bytes(packed)
        cut.write_bytes(packed[:-8])  # the trailer a crash never writes
        for path, damage in ((whole, None), (cut, "is cut off at its end")):
            self.assertEqual(HARNESS["scan_tape"](path), (3 * QUARTER, 3 * QUARTER + 47, False, damage))
        self.assertEqual(HARNESS["split_tapes"](self.tapes)[:2], (plain, [whole]))
        lines[2]["markets"][0]["open_utc"] += 1
        whole.write_bytes(gzip.compress("\n".join(map(json.dumps, lines)).encode()))
        self.assertTrue(HARNESS["scan_tape"](whole)[2])

    def test_lines_without_a_market_list_still_count_for_the_time(self):
        path = self.tapes / "frames-000001.jsonl"
        for lines in ([{"now_utc": 5}, {"now_utc": 9, "markets": [{"open_utc": 0}]}, {"now_utc": 12}],
                      [{"v": 1, "now_utc": 5}, {"v": 3, "n": 4, "markets": [{"open_utc": 0}]}, {"v": 3, "n": 3}]):
            path.write_text("".join(json.dumps(line) + "\n" for line in lines))
            self.assertEqual(HARNESS["scan_tape"](path), (5, 12, False, None))

    def test_damage_holes_and_recorded_hours_are_named(self):
        for index in (0, 1, 9):
            self.tape(index, last=(index + 1) * QUARTER)
        flags = HARNESS["split_tapes"](self.tapes)[3]
        self.assertEqual(flags, ["Longest hole between tapes: 105.0 minutes, before frames-000090.jsonl",
                                 "Holdout: 1 tape(s) starting 1970-01-01 02:15 UTC, 0.2 recorded hours"])
        for index in (0, 9):
            with open(self.tapes / f"frames-{99 - index:06}.jsonl", "a") as tape:
                tape.write('{"now_utc": 1')
        with open(self.tapes / "frames-000098.jsonl", "a") as tape:
            tape.write('not a line\n{"now_utc": 1800000}\n')
        tuning, holdout, _, flags = HARNESS["split_tapes"](self.tapes)
        self.assertEqual((len(tuning), len(holdout)), (2, 1))
        self.assertEqual(flags[:3], ["DAMAGED: frames-000099.jsonl is cut off at its end",
                                     "DAMAGED: frames-000098.jsonl has 1 unreadable line(s)",
                                     "frames-000090.jsonl is cut off at its end: normal for the newest tape"])
        whole = gzip.compress((self.tapes / "frames-000098.jsonl").read_bytes() * 50)
        broken = self.root / "broken.jsonl.gz"
        broken.write_bytes(whole[:-8] + b"wrong" + whole[-3:])
        self.assertIn("damaged", HARNESS["scan_tape"](broken)[3])

    def test_verdicts_ranking_and_invalid_json(self):
        for index in range(10):
            self.tape(index)
        self.candidate("steady", ["1.00", 40, 30], ["0.50", 16, 14])
        self.candidate("best-tuning", ["2.00", 40, 30], ["0.10", 16, 14])
        self.candidate("overfit", ["9.00", 70, 0], ["-0.01", 10, 25])
        board = self.evaluate(open_holdout=True)
        self.assertEqual([(row["strategy"], row["verdict"], row["reasons"]) for row in board["strategies"]], [
            ("best-tuning.json", "KEEP", []), ("steady.json", "KEEP", []),
            ("overfit.json", "DISCARD", ["holdout net not positive"])])
        self.assertEqual(board["strategies"][0]["holdout"]["top_skip_reason"], "a")
        self.assertEqual(board, self.evaluate(open_holdout=True))
        self.assertIn("| 1 | best-tuning.json | KEEP | 2.00 | 0.10 |", HARNESS["markdown"](board))
        self.candidate("fourth", ["1.00", 40, 30], ["0.50", 16, 14])
        with self.assertRaisesRegex(ValueError, "at most 3 finalists"):
            self.evaluate(open_holdout=True)

    def test_each_gate_discards_and_invalid_json_is_rejected(self):
        for index in range(10):
            self.tape(index)
        for tuning, holdout, reason in (
            (["3.00", 40, 30], ["5.00", 29, 0, 9], "low sample: 29 settled holdout trades, need 30"),
            (["0.00", 30, 30], ["4.00", 30, 5], "tuning net not positive"),
            (["1.00", 30, 30], ["0.00", 30, 5], "holdout net not positive"),
            # Every settled trade won, but the open purchase without a result cost more than that.
            (["1.00", 30, 30], ["-0.40", 30, 0, 1], "holdout net not positive"),
        ):
            self.candidate("only", tuning, holdout)
            self.assertEqual(self.evaluate(open_holdout=True)["strategies"][0]["reasons"], [reason])
        self.candidate("only", ["1.00", 40, 30], ["0.50", 16, 14], error="series_not_recorded")
        self.assertEqual(self.evaluate(open_holdout=True)["strategies"][0]["reasons"], [
            "tuning replay error: series_not_recorded", "holdout replay error: series_not_recorded"])
        row = self.evaluate()["strategies"][0]
        self.assertEqual((row["verdict"], row["reasons"]), ("DISCARD", ["tuning replay error: series_not_recorded"]))
        (self.candidates / "broken.json").write_text('{"format": 2,')
        board = self.evaluate(open_holdout=True)
        broken = board["strategies"][0]
        self.assertEqual((broken["strategy"], broken["verdict"], broken["tuning"]), ("broken.json", "DISCARD", None))
        self.assertIn("rejected by metten validate: $: bad file", broken["reasons"][0])
        (self.candidates / "tight-settings.json").write_text("{}")
        self.assertIn("tight-settings.json was skipped", " ".join(self.evaluate()["flags"]))

    def test_command_keeps_the_holdout_closed_unless_asked(self):
        for index in range(10):
            self.tape(index, corrupt=2)
        self.candidate("steady", ["1.00", 40, 30], ["0.50", 16, 14])
        for flags, verdict, windows in (([], "UNGRADED", ["tuning"]), (["--open-holdout"], "KEEP", ["tuning", "holdout"])):
            out = self.root / verdict
            done = subprocess.run([sys.executable, SCRIPT, *flags, "--metten", self.binary, "--out", out,
                                   self.candidates, self.settings, self.tapes], capture_output=True, text=True)
            self.assertEqual(done.returncode, 0, done.stderr)
            self.assertEqual((out / "scoreboard.md").read_text(), done.stdout)
            board = json.loads((out / "scoreboard.json").read_text())
            self.assertEqual((board["strategies"][0]["verdict"], list(board["windows"])), (verdict, windows))
            self.assertIn("tuning: 2 corrupt lines skipped", board["flags"])
        self.assertIn("Holdout: 3 tape(s) starting 1970-01-01 01:45 UTC",
                      (self.root / "UNGRADED/scoreboard.md").read_text())
        self.tape(0, lost=1)
        done = subprocess.run([sys.executable, SCRIPT, "--metten", self.binary, self.candidates, self.settings, self.tapes],
                              capture_output=True, text=True)
        self.assertEqual(done.returncode, 1)
        self.assertIn("a tape disappeared", done.stderr)

    @unittest.skipUnless(REAL_METTEN.is_file(), "needs a built target/release/metten")
    def test_real_binary_grades_both_windows(self):
        lines = (ROOT / "examples/btc15m-reversal-sample.jsonl").read_text().splitlines(keepends=True)
        (self.tapes / "frames-1.jsonl").write_text("".join(lines[:51]))
        (self.tapes / "frames-2.jsonl").write_text("".join(lines[51:]))
        for name in ("learning.json", "reversal-2tick.json"):
            shutil.copy(ROOT / "examples" / name, self.candidates)
        board = HARNESS["evaluate"](REAL_METTEN, self.candidates, ROOT / "examples/paper-settings.example.json",
                                    self.tapes, open_holdout=True)
        row = next(row for row in board["strategies"] if row["strategy"] == "learning.json")
        self.assertEqual((row["tuning"]["settled"], row["holdout"]["settled"]), (3, 2))
        self.assertEqual((row["tuning"]["net_usd"], row["holdout"]["net_usd"]), ("2.1903", "1.484"))
        self.assertEqual({row["verdict"] for row in board["strategies"]}, {"DISCARD"})

    def test_synthetic_or_missing_holdout_cannot_be_kept(self):
        self.candidate("steady", ["1.00", 40, 30], ["0.50", 16, 14])
        self.tape(0)
        self.assertEqual(self.evaluate(open_holdout=True)["strategies"][0]["reasons"], ["no holdout tape"])
        self.tape(8, offset=2000)
        board = self.evaluate(open_holdout=True)
        self.assertEqual(board["strategies"][0]["reasons"], ["synthetic tape"])
        self.assertIn("SYNTHETIC", " ".join(board["flags"]))

    def test_overlapping_tapes_are_refused(self):
        self.candidate("steady", ["1.00", 40, 30], ["0.50", 16, 14])
        # The long first tape reaches into the holdout although the last tuning tape does not.
        self.tape(0, last=9 * QUARTER)
        self.tape(1)
        self.tape(8)
        with self.assertRaisesRegex(ValueError, "overlap"):
            self.evaluate()
        self.tape(0, last=QUARTER + 5_000)
        self.assertEqual(self.evaluate(open_holdout=True)["strategies"][0]["verdict"], "KEEP")

    def test_holdout_opens_once(self):
        self.candidate("steady", ["1.00", 40, 30], ["0.50", 16, 14])
        self.tape(0)
        self.tape(8)
        self.evaluate(open_holdout=True)
        self.assertEqual((self.tapes / "holdout-opened.txt").read_text(), "steady.json\n")
        with self.assertRaisesRegex(ValueError, "already opened"):
            HARNESS["evaluate"](self.binary, self.candidates, self.settings, self.tapes, open_holdout=True)


# Loaded here so that every place that runs this file, GitHub's checks too, also runs the tests of the round's score.
globals().update(runpy.run_path(str(ROOT / "tests/score-round.test.py"), run_name="score_round_tests")["TESTS"])

if __name__ == "__main__":
    unittest.main()
