#!/usr/bin/env python3
"""The round's score on invented days and replays; no feeds, credentials or Rust build.

GitHub's checks run these through strategy-loop-eval.test.py. Every number, name and date here is invented.
"""
import contextlib
from fractions import Fraction
import gzip
import hashlib
import io
import json
import os
from pathlib import Path
import runpy
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest import mock
import zlib

ROOT = Path(__file__).resolve().parents[1]
SCORER = runpy.run_path(str(ROOT / "scripts/score-round.py"))
REAL = ROOT / "target/release/metten"
QUARTER, DAY = 900_000, 86_400_000
START = SCORER["parse_time"]("2030-01-01T00:00:00Z")
A, B = "KXBTC15M", "KXETH15M"
COMMIT = "c" * 40


def day(number):
    return SCORER["stamp"](START + number * DAY)


def opening(number, quarter):
    return START + number * DAY + quarter * QUARTER


def ticker(series, opened):
    return f"{series}-T{opened // QUARTER}"


class Score(unittest.TestCase):
    """The arithmetic alone, on the worked example."""

    def trade(self, quarter, won, price, fee, contracts=1):
        return {"open": quarter, "won": won, "contracts": contracts, "cost": price * 1_000_000 * contracts,
                "fee": round(fee * 1_000_000) * contracts}

    def example(self):
        return [self.trade(0, True, 52, 1.75), self.trade(0, False, 50, 1.75), self.trade(1, True, 40, 1.68),
                self.trade(2, True, 70, 1.47), self.trade(2, True, 68, 1.53), self.trade(4, False, 45, 1.74)]

    def test_worked_example(self):
        found = SCORER["score"](self.example())
        rounded, root = SCORER["rounded"], SCORER["root"]
        self.assertEqual((found["n"], found["net"]), (4, Fraction("34.33") / 4))
        self.assertEqual([rounded(found["net"]), rounded(root(found["squared_error"])), rounded(SCORER["ratio"](found)),
                          rounded(found["without_best"])], ["8.58", "22.54", "0.38", "-7.66"])
        for mark in (1, 7):
            self.assertEqual(SCORER["look_verdict"](found, {"pass": Fraction(mark), "drop": Fraction(-1)}, 1), "carry on")
        self.assertFalse(SCORER["tuning_passes"](found, 5, {"windows_per_trade": 9}))

    def test_trades_of_one_window_are_one_result(self):
        apart = [trade | {"open": number} for number, trade in enumerate(self.example())]
        self.assertEqual(SCORER["score"](apart)["n"], 6)

    def test_several_contracts_weigh_by_contract(self):
        found = SCORER["score"]([self.trade(0, True, 50, 0, contracts=3), self.trade(0, False, 50, 0)])
        self.assertEqual(found["net"], Fraction(3 * 49 - 51, 4))

    def test_marks_are_compared_without_rounding(self):
        # Results 1 and 3: net 2, standard error 1, ratio exactly 2.
        figures = {"n": 2, "net": Fraction(2), "squared_error": Fraction(1), "without_best": Fraction(1)}
        for mark, verdict in ((Fraction(2), "pass"), (Fraction(2) + Fraction(1, 10**30), "not passed")):
            self.assertEqual(SCORER["look_verdict"](figures, {"pass": mark}, 2), verdict)
        self.assertEqual(SCORER["look_verdict"](figures, {"pass": Fraction(2)}, 3), "not passed")
        self.assertEqual(SCORER["look_verdict"](figures | {"without_best": Fraction(0)}, {"pass": Fraction(2)}, 2), "not passed")
        down = figures | {"net": Fraction(-2)}
        for mark, verdict in ((Fraction(-2), "carry on"), (Fraction(-2) + Fraction(1, 10**30), "drop"), (Fraction(1), "drop")):
            self.assertEqual(SCORER["look_verdict"](down, {"pass": Fraction(3), "drop": mark}, 2), verdict)
        for few in ([], self.example()[:1]):
            self.assertEqual(SCORER["look_verdict"](SCORER["score"](few), {"pass": Fraction(2), "drop": Fraction(1)}, 1), "carry on")

    def test_tuning_needs_all_three_marks(self):
        good = {"n": 10, "net": Fraction(1), "squared_error": Fraction(1), "without_best": Fraction(1)}
        rules = {"windows_per_trade": 4}
        self.assertTrue(SCORER["tuning_passes"](good, 40, rules))
        self.assertFalse(SCORER["tuning_passes"](good, 41, rules))
        for name in ("net", "without_best"):
            self.assertFalse(SCORER["tuning_passes"](good | {name: Fraction(0)}, 40, rules))


class RoundScoring(unittest.TestCase):
    """The commands on an invented round: 2 tuning days, looks at 4 and 5 good days, 2 finalists of 3 ideas."""

    def setUp(self):
        directory = tempfile.TemporaryDirectory(prefix="metten-score-round-test-")
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        (self.root / "sealed").mkdir()
        self.settings = self.root / "round.json"
        self.ledger = self.root / "rounds.tsv"
        self.ledger.write_text("date\tsomething else\n2029-12-01\tnotes about score-round.py")
        (self.root / "paper.json").write_text("{}")
        self.metten = self.root / "metten"
        self.metten.write_text("program one")
        self.ideas = {}
        for idea in ("one", "two", "three"):
            self.ideas[idea] = {series: f"{series}/{idea}.json" for series in (A, B)}
            for file in self.ideas[idea].values():
                (self.root / file).parent.mkdir(exist_ok=True)
                (self.root / file).write_text(f"strategy {file}")
        self.plan = {
            "round": "demo", "rounds_file": "rounds.tsv", "folder": "sealed", "replay_settings": "paper.json",
            "ideas": self.ideas, "first_day": day(0), "tuning": {"good_days": 2, "windows_per_trade": 2, "finalists": 2},
            "looks": [{"good_days": 4, "pass": 50, "drop": -0.25}, {"good_days": 5, "pass": 1.5}],
            "pass_windows": 4, "hand_check_over_cents": 90, "covered_percent": 75, "result_mark": "blue-heron", "stop": {"failed_days_of_one_idea": 3, "days_left_out": 2}}
        self.save_settings()
        self.replays = 0

    def save_settings(self):
        self.settings.write_text(json.dumps(self.plan))

    def run_command(self, *words):
        out, errors = io.StringIO(), io.StringIO()
        with mock.patch.object(sys, "argv", ["score-round.py", str(self.settings), *map(str, words)]), \
                contextlib.redirect_stdout(out), contextlib.redirect_stderr(errors):
            code = SCORER["main"]() or 0
        return code, out.getvalue(), errors.getvalue()

    def works(self, *words):
        code, out, errors = self.run_command(*words)
        self.assertEqual((code, errors), (0, ""))
        return out

    def refused(self, why, *words, code=1):
        """Refused for the right reason, without a word about any result."""
        found, out, errors = self.run_command(*words)
        self.assertRegex(errors, why)
        self.assertEqual(found, code, errors)
        self.assertEqual(out, "")
        # Every invented purchase costs 41 or 43 cents, and every total says 777.77.
        for secret in ("777", "41", "43", "-T", "won", "yes", "net", "ratio"):
            self.assertNotIn(secret, errors.replace(str(self.root), ""))
        return errors

    def freeze(self):
        self.works("freeze", "--metten", self.metten, "--commit", COMMIT)

    def tapes(self, number):
        """A day's recording: two files of 12 hours, and their list."""
        folder = self.root / f"tapes-{number}"
        folder.mkdir(exist_ok=True)
        for part in (0, 1):
            first = START + number * DAY + part * DAY // 2
            lines = [{"v": 1, "now_utc": first}, {"v": 3, "n": DAY // 2 - 1000, "markets": [{"open_utc": opening(number, 9)}]}]
            (folder / f"frames-{part}.jsonl.gz").write_bytes(
                gzip.compress("".join(json.dumps(line) + "\n" for line in lines).encode(), mtime=0))
        self.list_tapes(number)
        return folder

    def list_tapes(self, number):
        lines = [f"{hashlib.sha256(path.read_bytes()).hexdigest()}  {path.stat().st_size}  {path.name}\n"
                 for path in sorted((self.root / f"tapes-{number}").iterdir())]
        (self.root / f"tapes-{number}.txt").write_text("".join(lines))

    def checking(self, number, lost=(), quarters=4, winners=None, skip=()):
        """The command that checks a day on which each coin had some markets, all won by "yes" unless told."""
        folder = self.root / f"tapes-{number}"
        folder = folder if folder.exists() else self.tapes(number)
        markets = [f"{name} {SCORER['stamp'](opened)} {(winners or {}).get(name, 'yes')}\n"
                   for quarter in range(quarters) for series in (A, B)
                   if (name := ticker(series, opened := opening(number, quarter))) not in skip]
        (self.root / f"markets-{number}.txt").write_text("# an invented list\n" + "".join(markets))
        self.judge(number, [line.split()[0] for line in markets], lost)
        return ["check", day(number), "--markets", self.root / f"markets-{number}.txt", "--result",
                self.root / f"result-{number}.json", "--recording-list", self.root / f"tapes-{number}.txt", "--recording", folder]

    def judge(self, number, markets, lost=()):
        """The day check's result: final and good, for the listed recording, with these markets lost."""
        opens = lambda name: SCORER["stamp"](int(name.split("-T")[1]) * QUARTER)
        series = {}
        for name in (A, B):
            listed = [{"market": market, "opens": opens(market), "lost": market in lost} for market in markets if market.startswith(name)]
            series[name] = {"verdict": "good", "covered": sum(not market["lost"] for market in listed), "markets": listed}
        recorded = [{"name": name, "bytes": int(size), "sha256": sha} for sha, size, name in
                    map(str.split, (self.root / f"tapes-{number}.txt").read_text().splitlines())]
        (self.root / f"result-{number}.json").write_text(json.dumps({
            "format": "day_result_1", "day": day(number), "verdict": "good", "final": True, "series": series, "recorded": recorded,
            "neighbours": [{"name": "frames-next.jsonl.gz", "bytes": 5, "sha256": "d" * 64}], "reading": "invented; blue-heron",
            "day_check_sha256": "e" * 64}))

    def change_result(self, number, change):
        path = self.root / f"result-{number}.json"
        said = json.loads(path.read_text())
        change(said)
        path.write_text(json.dumps(said))

    def buy(self, number, quarter, series=A, won=True, cost=41_000_000, **change):
        """One purchase. The market ends "yes", so a loser bought "no"; `won` None is a market without a result."""
        opened = opening(number, quarter)
        return {"ticker": ticker(series, opened), "open_utc_ms": opened, "side": "no" if won is False else "yes", "contracts_bought": 1,
                "contracts_sold": 0, "cost_usd_1e8": cost, "sale_proceeds_usd_1e8": 0, "fee_usd_1e8": 1_000_000,
                "realized_net_usd_1e8": None if won is None else 100_000_000 * won - cost - 1_000_000,
                "winning_side": "unknown" if won is None else "yes", **change}

    def usual(self, number):
        """What every idea buys unless told otherwise: four windows, which cost a little more in the later two."""
        return [self.buy(number, quarter, cost=(41 + 2 * (quarter > 1)) * 1_000_000) for quarter in range(4)]

    def replay(self, number, trades=None, ideas=None, change=None):
        """A replay's file, as `metten replay --markets-file` writes it."""
        self.replays += 1
        strategies, rows = [], []
        for idea in ideas or self.ideas:
            for series, file in self.ideas[idea].items():
                bought = (trades or {}).get(idea, self.usual(number))
                mine = [row | {"strategy_file": str(self.root / file)} for row in bought if row["ticker"].startswith(series)]
                rows += mine
                strategies.append({"strategy_file": str(self.root / file), "error": None, "control_state": "waiting",
                                   "markets_seen": len(mine),
                                   "filled_contracts": sum(row["contracts_bought"] for row in mine), "settled_net_usd": "777.77"})
        report = {"metten_version": "0.1.0", "all_strategies_replayed": True, "total_elapsed_ms": self.replays,
                  "recording_files": [{"name": path.name, "bytes": path.stat().st_size}
                                      for path in sorted((self.root / f"tapes-{number}").iterdir())],
                  "recording": {"incomplete_files": [], "skipped_corrupt_lines": 0}, "strategies": strategies, "markets": rows}
        if change:
            change(report)
        path = self.root / f"replay-{self.replays}.json"
        path.write_text(json.dumps(report))
        return path

    def sealing(self, number, *replays):
        return ["seal", "--metten", self.metten, day(number), *(replays or [self.replay(number)])]

    def whole_day(self, number, trades=None, ideas=None, **lists):
        self.works(*self.checking(number, **lists))
        self.assertEqual(self.works(*self.sealing(number, self.replay(number, trades, ideas))), "done\n")

    def worse(self, number):
        """Passes tuning with a lower ratio than the usual trades."""
        return [self.buy(number, quarter, cost=cost * 1_000_000) for quarter, cost in enumerate((41, 90, 41, 90))]

    def no_luck(self, number):
        return [self.buy(number, quarter, won=False) for quarter in range(4)]

    def tuned(self):
        """Idea three does not pass, idea one is ahead of idea two."""
        self.freeze()
        for number in (0, 1):
            self.whole_day(number, {"two": self.worse(number), "three": self.no_luck(number)})
        return self.works("tuning")

    def notes(self, kind):
        return [json.loads(line.split("\t")[4]) for line in self.ledger.read_text().splitlines()
                if line.split("\t")[1:4] == ["score-round", "demo", kind]]

    def change_note(self, kind, change):
        lines = []
        for line in self.ledger.read_text().splitlines():
            cells = line.split("\t")
            if cells[1:4] == ["score-round", "demo", kind]:
                said = json.loads(cells[4])
                change(said)
                line = "\t".join([*cells[:4], json.dumps(said)])
            lines.append(line)
        self.ledger.write_text("\n".join(lines) + "\n")

    # A whole round

    def test_a_round_from_tuning_to_the_last_look(self):
        out = self.tuned()
        for idea, verdict in (("one", "pass, goes on"), ("two", "pass, goes on"), ("three", "no pass: out")):
            self.assertIn(f"## {idea}: {verdict}", out)
        self.assertIn("Go on to the holdout: one, two", out)
        # 100 - 41 - 1 - 1 = 57 and 55 cents, each four times.
        self.assertIn("- windows with a trade: 8\n- 1 trade per windows: 1.00\n- win rate %: 100.0\n"
                      "- average price, cents: 42.00\n- net, cents: 56.00\n", out)
        self.assertEqual(list(self.notes("tuning")[0]["finalists"]), ["one", "two"])
        self.assertEqual(self.works("tuning"), out)
        mixed = lambda number: [*self.no_luck(number)[:2], *self.usual(number)[2:]]
        for number in (2, 3):
            self.whole_day(number, {"one": mixed(number), "two": self.no_luck(number)}, ["one", "two"])
        first = self.works("look", 4)
        self.assertIn("## one: carry on", first)
        self.assertIn("Days: 2, 2030-01-03T00:00:00Z to 2030-01-05T00:00:00Z", first)
        self.assertEqual(self.works("look", 4), first)
        # Identical losses have no standard error, so the ratio says nothing and the idea carries on.
        self.assertIn("## two: carry on", first)
        self.whole_day(4, {"two": self.no_luck(4)}, ["one", "two"])
        last = self.works("look", 5)
        self.assertIn("## one: pass", last)
        self.assertIn("## two: not passed", last)
        self.assertIn("- windows with a trade: 12\n", last)
        self.assertEqual([(look["good_days"], look["ideas"]["one"]["verdict"]) for look in self.notes("look")],
                         [(4, "carry on"), (5, "pass")])
        self.refused("no look is planned at 6", "look", 6)

    def test_a_dropped_or_passed_idea_is_settled(self):
        self.plan["looks"][0]["pass"] = 3
        self.plan["hand_check_over_cents"] = 50
        self.save_settings()
        self.tuned()
        bad = lambda number: [*self.no_luck(number)[:3], self.buy(number, 3, cost=43_000_000)]
        for number in (2, 3):
            self.whole_day(number, {"two": bad(number)}, ["one", "two"])
        # 57, -43, -43 and -43 cents: net below zero, but not far enough to drop.
        out = self.works("look", 4)
        self.assertIn("## one: pass", out)
        self.assertIn("check every trade by hand", out)
        self.assertIn("## two: drop", out)
        self.works(*self.checking(4))
        self.refused("no idea is left", *self.sealing(4))
        self.refused("no idea is left", "look", 5)

    def test_only_the_best_go_on(self):
        self.plan["tuning"]["finalists"] = 1
        self.save_settings()
        out = self.tuned()
        self.assertIn("## two: pass, but not among the best: out", out)
        self.works(*self.checking(2))
        self.refused("two.json is extra", *self.sealing(2, self.replay(2, ideas=["one", "two"])), code=3)
        self.works(*self.sealing(2, self.replay(2, ideas=["one"])))

    def test_the_highest_ratio_goes_on_not_the_highest_net(self):
        self.plan["tuning"]["finalists"] = 1
        self.save_settings()
        self.freeze()
        for number in (0, 1):
            steady = [self.buy(number, quarter, cost=cost * 1_000_000) for quarter, cost in enumerate((60, 61, 60, 61))]
            self.whole_day(number, {"one": self.worse(number)[:3], "two": steady, "three": []})
        out = self.works("tuning")
        self.assertIn("## one: pass, but not among the best: out", out)
        nets = [float(part.split("- net, cents: ")[1].split("\n")[0]) for part in out.split("\n## ")[1:3]]
        self.assertGreater(nets[0], nets[1])
        self.assertEqual(list(self.notes("tuning")[0]["finalists"]), ["two"])

    def test_quarter_hours_of_a_coin_the_idea_does_not_trade_do_not_count(self):
        del self.ideas["one"][B]
        self.save_settings()
        self.freeze()
        for number in (0, 1):
            self.whole_day(number, skip=[ticker(A, opening(number, 3))], trades={
                idea: self.usual(number)[:2] for idea in self.ideas})
        parts = self.works("tuning").split("\n## ")[1:]
        self.assertIn("- 1 trade per windows: 1.50\n", parts[0])
        self.assertIn("- 1 trade per windows: 2.00\n", parts[1])

    def test_the_average_price_is_per_contract(self):
        self.freeze()
        three = lambda number: self.buy(number, 0, cost=3 * 90_000_000, contracts_bought=3,
                                        realized_net_usd_1e8=3 * 100_000_000 - 3 * 90_000_000 - 1_000_000)
        for number in (0, 1):
            self.whole_day(number, {"one": [three(number), self.buy(number, 1, cost=50_000_000)]})
        self.assertIn("- average price, cents: 80.00\n", self.works("tuning"))

    def test_a_bad_day_is_never_one_of_the_good_days(self):
        self.freeze()
        self.whole_day(0)
        self.works("check", day(1), "--bad", "too many lost")
        self.refused("only 1 of 2 good days", "tuning")
        self.whole_day(2)
        out = self.works("tuning")
        self.assertEqual(self.notes("tuning")[0]["days"], [day(0), day(2)])
        self.assertIn("Bad days: 1\n", out)

    def test_a_run_that_ended_early_is_named_with_the_score_only(self):
        self.freeze()
        early = lambda report: report["strategies"][2].update(control_state="stopped")
        for number in (0, 1):
            self.assertEqual(self.works(*self.checking(number)).split("\n")[-2], "done")
            self.assertEqual(self.works(*self.sealing(number, self.replay(number, change=early if number else None))), "done\n")
        self.assertNotRegex(self.ledger.read_text(), "early|stopped")
        out = self.works("tuning")
        line = "- RAN ONLY PART OF THE DAY, stopped early: "
        self.assertIn(f"{line}KXBTC15M on 2030-01-02T00:00:00Z\n", out.split("\n## ")[2])
        self.assertEqual(out.count(line), 1)
        for number in (2, 3):
            self.works(*self.checking(number))
            self.works(*self.sealing(number, self.replay(number, ideas=["one", "two"], change=early if number == 3 else None)))
        out = self.works("look", 4)
        self.assertIn(f"{line}KXBTC15M on 2030-01-04T00:00:00Z\n", out.split("\n## ")[2])
        self.assertEqual(out.count(line), 1)

    def test_a_day_may_be_replayed_in_parts(self):
        self.freeze()
        self.works(*self.checking(0))
        parts = [self.replay(0, ideas=[idea]) for idea in self.ideas]
        self.refused("twice", *self.sealing(0, parts[0], parts[0]))
        self.assertEqual(self.works(*self.sealing(0, *parts)), "done\n")
        self.assertFalse(any(path.exists() for path in parts))

    # What counts

    def test_a_lost_market_removes_one_coins_trade_only(self):
        self.freeze()
        both = lambda number: [*self.usual(number), self.buy(number, 0, B, won=False)]
        for number in (0, 1):
            self.whole_day(number, {"one": both(number)}, lost=[ticker(B, opening(number, 0)), ticker(A, opening(number, 1))])
        out = self.works("tuning").split("## one")[1].split("##")[0]
        # Six windows: 57 + 55 + 55 on each day. The ETH loss of the first window is out, its BTC trade stays.
        self.assertIn("- windows with a trade: 6\n- 1 trade per windows: 1.33\n", out)
        self.assertIn("- net, cents: 55.67\n", out)
        self.assertIn("- trades removed by the lost list: 4\n", out)
        # Put back: (57 - 43) / 2 = 7, 57, 55 and 55.
        self.assertIn("- net with them (information only): 43.50\n", out)

    def test_windows_without_a_listed_market_do_not_count(self):
        self.freeze()
        for number in (0, 1):
            self.whole_day(number, {"one": self.usual(number)[:1], "two": [], "three": []}, quarters=8,
                           lost=[ticker(A, opening(number, 1)), ticker(B, opening(number, 1)), ticker(B, opening(number, 2))],
                           skip=[ticker(series, opening(number, 3)) for series in (A, B)])
        # 8 quarter hours, one with both coins lost and one without any market: 6 count.
        self.assertIn("- 1 trade per windows: 6.00\n", self.works("tuning"))

    def test_a_lost_trade_and_one_without_a_result_score_alike(self):
        self.freeze()
        for number in (0, 1):
            self.whole_day(number, {"one": [self.buy(number, 0, won=False), self.buy(number, 1)],
                                    "two": [self.buy(number, 0, won=None), self.buy(number, 1)],
                                    "three": [self.buy(number, 0), self.buy(number, 1, won=None)]},
                           winners={ticker(A, opening(number, 0)): "unknown"})
        parts = self.works("tuning").split("\n## ")[1:]
        self.assertEqual(parts[0].split("unknown results")[0].split("\n", 1)[1], parts[1].split("unknown results")[0].split("\n", 1)[1])
        self.assertIn("unknown results, counted as lost: 2\n", parts[1])
        # Kalshi's saved result says that the market of idea three was won.
        self.assertIn("win rate %: 100.0\n", parts[2])

    def test_a_window_counts_in_the_day_it_opens_in(self):
        self.freeze()
        edge = [self.buy(0, 95), self.buy(1, 0), self.buy(-1, 95)]
        self.whole_day(0, {"one": edge}, quarters=96)
        self.whole_day(1, {"one": edge})
        sealed = [zlib.decompressobj().decompress(path.read_bytes()) for path in sorted((self.root / "sealed").glob("*.sealed"))]
        self.assertEqual([[trade[0] for trade in json.loads(pack)["trades"][f"one {A}"]] for pack in sealed],
                         [[ticker(A, opening(0, 95))], [ticker(A, opening(1, 0))]])
        self.assertIn("- windows with a trade: 2\n", self.works("tuning"))

    # What costs a day

    def costs_the_day(self, why, change=None, ideas=None):
        self.freeze()
        self.works(*self.checking(0))
        self.refused(why, *self.sealing(0, self.replay(0, ideas=ideas, change=change)), code=3)
        self.assertEqual(self.notes("sealed"), [])
        self.refused("only 0 of 2|not replayed|only 1 of 2", "tuning")

    def test_a_missing_strategy_file_costs_the_day(self):
        self.costs_the_day("strategy file of two KXBTC15M is missing from the results", ideas=["one", "three"])

    def test_an_extra_strategy_file_costs_the_day(self):
        (self.root / "strange.json").write_text("another strategy")
        self.costs_the_day("strange.json is extra", lambda report: report["strategies"].append(
            report["strategies"][0] | {"strategy_file": str(self.root / "strange.json")}))

    def test_a_strategy_file_reported_twice_costs_the_day(self):
        self.costs_the_day("one KXBTC15M is there twice", lambda report: report["strategies"].append(report["strategies"][0]))

    def test_an_error_of_one_strategy_costs_the_day(self):
        def change(report):
            report["all_strategies_replayed"] = False
            report["strategies"][1]["error"] = "stopped with 777.77 lost"
        self.costs_the_day("strategy file one.json ended with a replay error", change)
        self.assertEqual(self.notes("failed")[0]["ideas"], ["one"])

    def test_not_all_strategies_replayed_costs_the_day(self):
        self.costs_the_day("not every strategy was replayed", lambda report: report.update(all_strategies_replayed=False))

    def test_an_incomplete_recording_file_costs_the_day(self):
        self.costs_the_day("damaged recording file frames-1", lambda report: report["recording"].update(
            incomplete_files=["frames-1.jsonl.gz"]))

    def test_damaged_lines_cost_the_day(self):
        self.costs_the_day("damaged lines", lambda report: report["recording"].update(skipped_corrupt_lines=1))

    def test_a_missing_recorded_file_costs_the_day(self):
        self.costs_the_day("frames-1.jsonl.gz is missing", lambda report: report["recording_files"].pop())

    def test_an_extra_recorded_file_costs_the_day(self):
        self.costs_the_day("frames-2.jsonl.gz is not in the day's list", lambda report: report["recording_files"].append(
            {"name": "frames-2.jsonl.gz", "bytes": 5}))

    def test_a_recorded_file_read_twice_costs_the_day(self):
        self.costs_the_day("frames-0.jsonl.gz was read twice", lambda report: report["recording_files"].append(
            report["recording_files"][0]))

    def test_a_shorter_recorded_file_costs_the_day(self):
        self.costs_the_day("frames-0.jsonl.gz has another size", lambda report: report["recording_files"][0].update(bytes=5))

    def test_a_day_that_fails_twice_is_left_out_for_every_idea(self):
        self.freeze()
        broken = lambda report: report["recording"].update(skipped_corrupt_lines=3)
        self.works(*self.checking(0))
        first = self.replay(0, change=broken)
        self.refused("replay the day once more", *self.sealing(0, first), code=3)
        self.refused("already counted", *self.sealing(0, first))
        self.refused("left out for every idea", *self.sealing(0, self.replay(0, change=broken)), code=4)
        self.refused("left out, and stays out", *self.sealing(0, self.replay(0)))
        self.whole_day(1)
        self.works(*self.checking(2))
        self.refused("2030-01-03T00:00:00Z is not replayed", "tuning")
        self.works(*self.sealing(2))
        out = self.works("tuning")
        self.assertIn("Days: 2, 2030-01-02T00:00:00Z to", out)
        self.assertIn("Days left out for a damaged line or replay error: 1\n", out)

    def test_a_replay_without_a_file_counts_too(self):
        self.freeze()
        self.works(*self.checking(0))
        broken = self.root / self.ideas["two"][A]
        self.refused("no file for two.json", "failed", day(0), "--strategy", broken, code=3)
        self.assertEqual(self.notes("failed")[0]["ideas"], ["two"])
        self.works(*self.checking(0))
        self.refused("left out for every idea", "failed", day(0), code=4)

    def test_one_failure_counts_once(self):
        self.freeze()
        self.works(*self.checking(0))
        self.refused("once more", "failed", day(0), code=3)
        for words in (["failed", day(0)], ["failed", day(0), "--strategy", self.root / self.ideas["two"][A]],
                      self.sealing(0, self.replay(0, ideas=["one"]))):
            self.refused("already counted.*check", *words)
        self.assertEqual(len(self.notes("failed")), 1)
        self.works(*self.checking(0))
        self.refused("left out for every idea", *self.sealing(0, self.replay(0, ideas=["one"])), code=4)

    def test_a_failed_part_counts_once_in_any_set_of_parts(self):
        self.freeze()
        self.works(*self.checking(0))
        broken = lambda report: report["strategies"][0].update(error="777.77")
        bad, good, rest = self.replay(0, ideas=["one"], change=broken), self.replay(0, ideas=["two"]), self.replay(0, ideas=["three"])
        self.refused("one.json ended with a replay error", *self.sealing(0, bad, good, rest), code=3)
        for parts in ([bad], [bad, good, self.replay(0, ideas=["three"])], [rest, good, bad]):
            self.refused("already counted", *self.sealing(0, *parts))
        self.assertEqual(len(self.notes("failed")), 1)
        again = self.replay(0, ideas=["one"], change=broken)
        self.refused("left out for every idea", *self.sealing(0, again, good, rest), code=4)

    def test_a_failed_part_counts_once_while_other_parts_are_missing(self):
        self.freeze()
        self.works(*self.checking(0))
        bad = self.replay(0, ideas=["one"], change=lambda report: report["strategies"][0].update(error="777.77"))
        self.refused("once more", *self.sealing(0, bad), code=3)
        self.refused("already counted", *self.sealing(0, bad, self.replay(0, ideas=["two"])))
        self.refused("already counted", *self.sealing(0, bad, self.replay(0, ideas=["three"])))
        self.assertEqual(len(self.notes("failed")), 1)
        self.works(*self.sealing(0, *(self.replay(0, ideas=[idea]) for idea in self.ideas)))

    def test_a_new_failed_part_beside_a_counted_one_is_a_second_failure(self):
        self.freeze()
        self.works(*self.checking(0))
        broken = lambda report: report["strategies"][0].update(error="777.77")
        first, rest = self.replay(0, ideas=["one"], change=broken), self.replay(0, ideas=["two", "three"])
        self.refused("once more", *self.sealing(0, first, rest), code=3)
        worse = self.replay(0, ideas=["two", "three"], change=broken)
        self.refused("left out for every idea", *self.sealing(0, first, worse), code=4)

    def test_a_strategy_missing_from_two_replays_is_two_failures(self):
        self.freeze()
        self.works(*self.checking(0))
        parts = [self.replay(0, ideas=["one"]), self.replay(0, ideas=["two"])]
        self.refused("three KXBTC15M is missing", *self.sealing(0, *parts), code=3)
        self.refused("same replay was already counted", *self.sealing(0, *parts))
        self.refused("left out for every idea", *self.sealing(0, self.replay(0, ideas=["one", "two"])), code=4)

    def test_good_parts_may_be_used_again_after_a_failure(self):
        self.freeze()
        self.works(*self.checking(0))
        bad = self.replay(0, ideas=["one"], change=lambda report: report["strategies"][0].update(error="777.77"))
        rest = self.replay(0, ideas=["two", "three"])
        self.refused("once more", *self.sealing(0, bad, rest), code=3)
        self.works(*self.sealing(0, self.replay(0, ideas=["one"]), rest))

    def test_two_failures_of_an_idea_on_one_day_are_one_failed_day(self):
        self.plan["stop"]["failed_days_of_one_idea"] = 2
        self.save_settings()
        self.freeze()
        self.works(*self.checking(0))
        broken = lambda report: report["strategies"][0].update(error="777.77")
        self.refused("once more", *self.sealing(0, self.replay(0, change=broken)), code=3)
        self.refused("left out for every idea", *self.sealing(0, self.replay(0, change=broken)), code=4)

    def test_one_idea_failing_too_often_stops_the_job(self):
        self.plan["stop"]["failed_days_of_one_idea"] = 2
        self.save_settings()
        self.freeze()
        for number, code in ((0, 3), (1, 5)):
            self.works(*self.checking(number))
            self.refused("idea two failed on 2 days" if code == 5 else "once more", "failed", day(number), "--strategy",
                         self.root / self.ideas["two"][A], self.root / self.ideas["two"][B], code=code)
        for words in (self.checking(2), self.sealing(1), ["tuning"], ["look", 4]):
            self.refused("the round is stopped", *words, code=5)
        self.works("resume", "the person in charge: chance")
        self.works(*self.sealing(0))
        self.refused("not stopped", "resume", "again")

    def test_too_many_days_left_out_stop_the_job(self):
        self.freeze()
        for number in (0, 1):
            self.works(*self.checking(number))
            self.refused("once more", "failed", day(number), code=3)
            self.works(*self.checking(number))
            self.refused("STOP, 2 days are left out" if number else "is left out", "failed", day(number), code=5 if number else 4)
        self.refused("stopped", *self.checking(2), code=5)

    # What is refused without counting

    def test_a_contract_sold_early_stops_the_scoring(self):
        self.freeze()
        self.works(*self.checking(0))
        sold = self.buy(0, 0, contracts_sold=1, sale_proceeds_usd_1e8=43_000_000, winning_side="unknown")
        self.refused("sold early", *self.sealing(0, self.replay(0, {"two": [sold]})))
        self.assertEqual(self.notes("failed") + self.notes("sealed"), [])

    def test_a_left_over_partial_file_never_counts(self):
        self.freeze()
        self.works(*self.checking(0))
        partial = self.replay(0).rename(self.root / "day.json.12-34.partial")
        self.refused("left over from a replay that was killed", *self.sealing(0, partial))
        self.assertTrue(partial.exists())
        whole = self.replay(0).rename(self.root / "sealed/20300101.sealed.partial")
        self.refused("only 1 of 2", "tuning")
        self.assertTrue(whole.exists())

    def test_a_broken_or_untrue_replay_file_is_refused(self):
        self.freeze()
        self.works(*self.checking(0))
        cut = self.replay(0)
        cut.write_text(cut.read_text()[:-40])
        self.refused("is not a whole file", *self.sealing(0, cut))
        self.refused("cannot read", *self.sealing(0, self.root / "nowhere.json"))
        for change, why in (
                (lambda report: report["markets"].pop(), "do not add up"),
                (lambda report: report["markets"][0].update(cost_usd_1e8=-1), "cannot be right"),
                (lambda report: report["markets"][0].update(winning_side="no"), "cannot be right"),
                (lambda report: report["markets"][0].update(side=None), "cannot be right"),
                (lambda report: report["markets"][0].update(ticker=ticker(B, opening(0, 0))), "cannot be right"),
                (lambda report: report["strategies"][0].pop("control_state"), "is not a whole file"),
                (lambda report: report["markets"].append(report["markets"][0]), "cannot be right"),
                (lambda report: report["markets"][0].update(open_utc_ms=opening(0, 7)), "not in the day's list of markets")):
            self.refused(why, *self.sealing(0, self.replay(0, change=change)))
        self.assertEqual(self.notes("failed"), [])

    def test_two_different_winners_are_for_the_person_in_charge(self):
        self.freeze()
        self.works(*self.checking(0, winners={ticker(A, opening(0, 1)): "no"}))
        self.refused("name different winners", *self.sealing(0))

    def test_rows_from_another_program_are_refused(self):
        self.tuned()
        self.works(*self.checking(2))
        self.metten.write_text("program two")
        self.refused("is not the round's program", *self.sealing(2, self.replay(2, ideas=["one", "two"])))

    def test_another_program_is_taken_only_if_every_day_is_the_same(self):
        self.freeze()
        for number in (0, 1):
            self.whole_day(number)
        self.metten.write_text("program two")
        words = ["compare", "--metten", self.metten, "--commit", "d" * 40, "--day", day(0), self.replay(0)]
        self.refused("needs every day already replayed: 2030-01-02", *words)
        other = self.replay(1, {"three": self.worse(1)})
        self.assertEqual(self.run_command(*words, "--day", day(1), other), (1, "different\n", ""))
        self.works(*self.checking(2))
        self.refused("not the round's program", *self.sealing(2))
        self.assertEqual(self.works(*words, "--day", day(1), self.replay(1)), "same\n")
        self.works("tuning")
        self.works(*self.sealing(2, self.replay(2, ideas=["one", "two"])))

    def test_changed_files_and_settings_are_refused(self):
        self.refused("use freeze first", *self.checking(0))
        self.freeze()
        self.freeze()
        for path, name in ((self.settings, "settings"), (self.root / "paper.json", "replay_settings"),
                           (self.root / self.ideas["two"][B], "two KXETH15M")):
            before = path.read_text()
            path.write_text(before + " ")
            self.refused(f"changed since the round was frozen: {name}", *self.checking(0))
            self.refused("frozen with another", "freeze", "--metten", self.metten, "--commit", COMMIT)
            path.write_text(before)
        self.works(*self.checking(0))

    def test_a_day_is_fixed_before_its_replay(self):
        self.freeze()
        self.works(*self.checking(0))
        self.works(*self.checking(0))
        self.refused("was checked with other lists", *self.checking(0, lost=[ticker(A, opening(0, 1))]))
        self.refused("never changed", "check", day(0), "--bad", "too many lost")
        self.refused("was not checked before its replay", *self.sealing(1, self.replay(0)))
        self.refused("not the start of a day", "check", "2030-01-02T01:00:00Z", "--bad", "x")
        self.works("check", day(1), "--bad", "too many lost")
        self.refused("noted as bad", *self.checking(1))
        self.refused("is a bad day", *self.sealing(1))
        lists = next((self.root / "sealed").glob("*.day"))
        lists.write_text(lists.read_text() + " ")
        self.refused("the lists of 2030-01-01T00:00:00Z were changed", *self.sealing(0))

    def test_wrong_lists_are_refused(self):
        self.freeze()
        for change, why in ((dict(skip=[ticker(B, opening(0, quarter)) for quarter in range(4)]), "lists no market of KXETH15M"),
                            (dict(quarters=97), "no market of this round and day")):
            code, _, errors = self.run_command(*self.checking(0, **change))
            self.assertEqual(code, 1)
            self.assertIn(why, errors)
        for name, text, why in (("markets", "KXBTC15M-T1 tomorrow\n", "line 1, is not TICKER"),
                                ("markets", "".join(f"KXBTC15M-{name} {day(0)} yes\n" for name in "XY"), "KXBTC15M-Y is there twice"),
                                ("tapes", "", "is empty or names a file twice")):
            words = self.checking(0)
            (self.root / f"{name}-0.txt").write_text(text)
            code, _, errors = self.run_command(*words)
            self.assertEqual(code, 1)
            self.assertIn(why, errors)
        self.assertEqual(self.notes("day"), [])

    # The holdout

    def test_sealed_days_stay_closed_until_the_look(self):
        self.freeze()
        self.works(*self.checking(0))
        self.works(*self.sealing(0))
        self.refused("only 1 of 2 good days", "tuning")
        self.whole_day(1)
        self.refused("finalists and dates are not in the rounds file", "look", 4)
        self.works(*self.checking(2))
        self.refused("finalists are not in the rounds file yet", *self.sealing(2))
        self.works("tuning")
        self.works(*self.sealing(2, self.replay(2, ideas=["one", "two"])))
        self.refused("only 3 of 4 good days so far", "look", 4)
        self.refused("no look is planned at 3", "look", 3)
        self.works(*self.checking(3))
        self.refused("2030-01-04T00:00:00Z is not replayed and sealed yet", "look", 4)
        self.works(*self.sealing(3, self.replay(3, ideas=["one", "two"])))
        before = self.ledger.read_text()
        for kind, twice in (("freeze", True), ("tuning", True), ("look", False)):
            line = next((line for line in before.splitlines() if f"\t{kind}\t" in line),
                        "now\tscore-round\tdemo\tlook\t" + json.dumps({"good_days": 3, "days": [], "ideas": {}}))
            self.ledger.write_text(before + line + "\n")
            self.refused(f"two lines '{kind}'" if twice else "a look that was not planned", "look", 4)
        self.ledger.write_text(before)
        self.whole_day(4, ideas=["one", "two"])
        self.refused("the look at 4 good days comes first", "look", 5)
        self.assertEqual(self.notes("look"), [])
        self.works("look", 4)

    def test_a_sealed_file_says_nothing_by_its_size_or_text(self):
        self.freeze()
        self.whole_day(0, {"one": [], "two": [], "three": []})
        self.whole_day(1)
        sealed = sorted((self.root / "sealed").glob("*.sealed"))
        self.assertEqual(sealed[0].stat().st_size, sealed[1].stat().st_size)
        self.assertEqual(sealed[1].stat().st_mode & 0o77, 0)
        self.assertNotIn(b"KXBTC15M", sealed[1].read_bytes())

    def ready_to_look(self):
        self.tuned()
        for number in (2, 3):
            self.whole_day(number, ideas=["one", "two"])
        return sorted((self.root / "sealed").glob("*.sealed"))

    def test_a_missing_altered_or_repeated_day_is_refused(self):
        sealed = self.ready_to_look()
        whole = sealed[2].read_bytes()
        sealed[2].write_bytes(whole[:-1] + b"x")
        self.refused("sealed file of 2030-01-03T00:00:00Z was changed", "look", 4)
        sealed[2].unlink()
        self.refused("sealed file of 2030-01-03T00:00:00Z is missing", "look", 4)
        sealed[2].write_bytes(sealed[3].read_bytes())
        self.refused("was changed", "look", 4)
        other = hashlib.sha256(sealed[3].read_bytes()).hexdigest()
        before = self.ledger.read_text()
        self.change_note("sealed", lambda said: said.update(sha256=other) if said["day"] == day(2) else None)
        self.refused("is of another day", "look", 4)
        sealed[2].write_bytes(whole)
        line = next(line for line in before.splitlines() if "\tsealed\t" in line and day(2) in line)
        self.ledger.write_text(before + line + "\n")
        self.refused("two lines 'sealed' for 2030-01-03", "look", 4)
        self.ledger.write_text(before)
        self.works("look", 4)

    def test_a_bad_day_among_the_sealed_ones_gives_no_verdict(self):
        path = self.ready_to_look()[3]
        pack = json.loads(zlib.decompressobj().decompress(path.read_bytes()))
        for change, why in (({"damaged_lines": 1}, "no verdict"), ({"errors": 1}, "no verdict"),
                            ({"program": {"commit": "e" * 40, "sha256": "0"}}, "another program"),
                            ({"files": pack["files"] | {"one": {A: "0", B: "1"}}}, "other files"),
                            ({"files": {"two": pack["files"]["two"]}}, "sealed without one")):
            data = zlib.compress(json.dumps(pack | change).encode())
            path.write_bytes(data)
            self.change_note("sealed", lambda said: said.update(sha256=hashlib.sha256(data).hexdigest())
                             if said["day"] == day(3) else None)
            self.refused(why, "look", 4)
        self.assertEqual(self.notes("look"), [])

    def test_other_finalists_or_a_second_look_with_other_files_are_refused(self):
        self.ready_to_look()
        before = self.ledger.read_text()
        for change in (lambda said: said["finalists"].pop("two"),
                       lambda said: said["finalists"].update(three=self.notes("freeze")[0]["ideas"]["three"])):
            self.change_note("tuning", change)
            self.refused("has another 'tuning'", "look", 4)
            self.ledger.write_text(before)
        self.works("look", 4)
        self.change_note("look", lambda said: said["sealed"].update({day(2): "0"}))
        self.refused("has another 'look'", "look", 4)

    def test_days_looked_at_are_used_for_every_other_round(self):
        self.ready_to_look()
        self.works("look", 4)
        self.plan["round"] = "next"
        self.save_settings()
        self.freeze()
        self.works(*self.checking(1))
        self.refused("already looked at in another round", *self.checking(2))

    def test_an_unreadable_line_in_the_rounds_file_is_refused(self):
        self.freeze()
        self.ledger.write_text(self.ledger.read_text().replace("\tfreeze\t", " freeze "))
        self.refused("line 3 of the rounds file cannot be read", *self.checking(0))

    def test_an_unexpected_fault_shows_no_result(self):
        self.ready_to_look()
        with mock.patch.dict(SCORER["look"].__globals__, show=mock.Mock(side_effect=RuntimeError("777.77"))):
            code, out, errors = self.run_command("look", 4)
        self.assertEqual((code, out), (1, ""))
        self.assertRegex(errors, r"^No score: RuntimeError in line \d+ of \S+\n$")

    # The recording

    def check_finds(self, why):
        code, out, errors = self.run_command(*self.checking(0))
        self.assertEqual(code, 1)
        self.assertRegex(errors, why)
        return out

    def test_a_sound_recording_passes(self):
        self.freeze()
        out = self.works(*self.checking(0, lost=[ticker(A, opening(0, 1))]))
        self.assertIn("KXBTC15M 4 markets listed, 1 lost\n", out)
        self.assertTrue(out.endswith("lost\ndone\n"), out)
        self.assertNotIn("Hole", out)

    def test_missing_extra_shorter_and_damaged_recorded_files_are_named(self):
        self.freeze()
        folder = self.tapes(0)
        second = folder / "frames-1.jsonl.gz"
        whole = second.read_bytes()
        second.write_bytes(whole[:-8])
        self.check_finds("frames-1.jsonl.gz has another size.*frames-1.jsonl.gz is cut off at its end")
        second.write_bytes(whole[:-1] + bytes([whole[-1] ^ 1]))
        self.check_finds("frames-1.jsonl.gz has another checksum.*damaged")
        second.unlink()
        self.assertIn("Hole of 720.0 minutes between frames-0.jsonl.gz and the day's end", self.check_finds("frames-1.jsonl.gz is missing"))
        second.write_bytes(whole)
        (folder / "frames-2.jsonl.gz").write_bytes(whole)
        self.check_finds("frames-2.jsonl.gz is not in the day's list")
        (folder / "frames-2.jsonl.gz").unlink()
        self.works(*self.checking(0))

    def spoil(self, number):
        """Change one bit of a recorded file after its list was written, and return how to mend it."""
        path = self.tapes(number) / "frames-1.jsonl.gz"
        whole = path.read_bytes()
        path.write_bytes(whole[:-1] + bytes([whole[-1] ^ 1]))
        return lambda: path.write_bytes(whole)

    def not_sealed(self, number, why):
        replay = self.replay(number)
        self.refused(f"recording has not passed its check: .*{why}", *self.sealing(number, replay))
        self.assertTrue(replay.exists())
        self.assertEqual(self.notes("sealed") + self.notes("failed"), [])

    def test_a_day_is_sealed_only_after_its_recording_passed(self):
        self.freeze()
        mend = self.spoil(0)
        self.check_finds("frames-1.jsonl.gz has another checksum")
        self.not_sealed(0, "frames-1.jsonl.gz has another checksum")
        mend()
        self.refused("was checked with other lists", *self.checking(0, lost=[ticker(A, opening(0, 1))]))
        self.works(*self.checking(0))
        self.works(*self.sealing(0))
        self.whole_day(1)
        self.works("tuning")

    def test_a_missing_or_extra_file_at_the_check_keeps_the_day_closed(self):
        self.freeze()
        folder = self.tapes(0)
        second, third = folder / "frames-1.jsonl.gz", folder / "frames-2.jsonl.gz"
        whole = second.read_bytes()
        second.unlink()
        self.check_finds("frames-1.jsonl.gz is missing")
        second.write_bytes(whole)
        self.not_sealed(0, "frames-1.jsonl.gz is missing")
        third.write_bytes(whole)
        self.check_finds("frames-2.jsonl.gz is not in the day's list")
        third.unlink()
        self.not_sealed(0, "frames-2.jsonl.gz is not in the day's list")
        self.works(*self.checking(0))
        self.works(*self.sealing(0))

    def test_the_latest_check_before_the_seal_decides(self):
        self.freeze()
        self.works(*self.checking(0))
        mend = self.spoil(0)
        self.check_finds("another checksum")
        self.not_sealed(0, "another checksum")
        mend()
        self.works(*self.checking(0))
        self.works(*self.sealing(0))
        self.whole_day(1)
        # What happens to the copy after the seal changes nothing.
        self.spoil(0)
        self.check_finds("another checksum")
        self.works("tuning")

    def test_a_check_that_broke_off_is_no_pass(self):
        self.freeze()
        words, note = self.checking(0), SCORER["Round"].note

        def breaks(round_, kind, said):
            if kind == "recording":
                raise RuntimeError
            note(round_, kind, said)
        with mock.patch.object(SCORER["Round"], "note", breaks):
            self.assertEqual(self.run_command(*words)[0], 1)
        self.not_sealed(0, "no check was finished")

    def test_a_lasting_fault_of_the_recording_costs_the_day(self):
        self.freeze()
        self.spoil(0)
        self.check_finds("another checksum")
        words = ["failed", day(0), "--recording", self.root / "tapes-0"]
        self.refused("frames-1.jsonl.gz has another checksum.*once more", *words, code=3)
        self.refused("already counted.*check", *words)
        self.check_finds("another checksum")
        self.refused("recording has not passed its check", *self.sealing(0))
        self.refused("left out for every idea", *words, code=4)
        self.assertEqual([said["ideas"] for said in self.notes("failed")], [[], []])
        for number in (1, 2):
            self.whole_day(number)
        out = self.works("tuning")
        self.assertIn("Days: 2, 2030-01-02T00:00:00Z to", out)
        self.assertIn("another checksum", out)

    def test_a_fault_that_a_new_copy_mends_does_not_cost_the_day(self):
        self.freeze()
        mend = self.spoil(0)
        self.check_finds("another checksum")
        words = ["failed", day(0), "--recording", self.root / "tapes-0"]
        self.refused("once more", *words, code=3)
        mend()
        self.refused("nothing is wrong with this recording", *words)
        self.works(*self.checking(0))
        self.refused("has passed its check", *words)
        self.works(*self.sealing(0))
        self.assertEqual(len(self.notes("failed")), 1)

    @unittest.skipIf(os.geteuid() == 0, "root reads every file")
    def test_an_unreadable_recorded_file_is_a_fault_too(self):
        self.freeze()
        folder = self.tapes(0)
        words = self.checking(0)
        (folder / "frames-1.jsonl.gz").chmod(0)
        code, _, errors = self.run_command(*words)
        self.assertEqual(code, 1)
        self.assertIn("frames-1.jsonl.gz cannot be read", errors)
        code, _, errors = self.run_command("failed", day(0), "--recording", folder)
        self.assertEqual(code, 3)
        self.assertIn("frames-1.jsonl.gz cannot be read", errors)

    def tape(self, number, *hours):
        """A day's recording with one file for each pair of hours, counted from the day's start."""
        folder = self.root / f"tapes-{number}"
        shutil.rmtree(folder, ignore_errors=True)
        folder.mkdir()
        for part, pair in enumerate(hours):
            lines = [{"v": 1, "now_utc": START + number * DAY + round(hour * 3_600_000)} for hour in pair]
            (folder / f"frames-{part}.jsonl").write_text("".join(json.dumps(line) + "\n" for line in lines))
        self.list_tapes(number)

    def test_another_days_recording_is_refused_before_the_lists_are_fixed(self):
        self.freeze()
        outside = "frames-{}.jsonl lies outside the day"
        for hours, why in (([(24, 48)], outside.format(0)), ([(-24, -0.001)], outside.format(0)),
                           ([(0, 24), (24, 25)], outside.format(1)), ([(-2, -1), (0, 24)], outside.format(0)),
                           ([(5, 5)], "no recorded time inside the day")):
            self.tape(0, *hours)
            out = self.check_finds(why)
            self.assertNotIn("done", out)
            self.assertNotIn("hours", out)
        self.assertEqual(self.notes("day") + self.notes("recording"), [])
        self.assertEqual(list((self.root / "sealed").iterdir()), [])
        self.tape(0, (0, 24))
        self.works(*self.checking(0))
        self.works(*self.sealing(0))

    def test_a_wrong_copy_after_the_lists_are_fixed_keeps_the_day_closed(self):
        self.freeze()
        self.tape(0, (0, 24))
        self.works(*self.checking(0))
        path = self.root / "tapes-0/frames-0.jsonl"
        path.write_text(path.read_text().replace(str(START), str(START + DAY)).replace(str(START + DAY), str(START + 2 * DAY)))
        words = ["check", day(0), "--markets", self.root / "markets-0.txt", "--result", self.root / "result-0.json",
                 "--recording-list", self.root / "tapes-0.txt", "--recording", self.root / "tapes-0"]
        self.assertEqual(self.run_command(*words)[0], 1)
        self.not_sealed(0, "lies outside the day")

    def test_a_single_unreadable_file_is_no_mix_up(self):
        self.freeze()
        self.tape(0, (0, 24))
        (self.root / "tapes-0/frames-0.jsonl").write_text("damaged\n")
        self.list_tapes(0)
        self.check_finds("has 1 unreadable|is cut off")
        self.refused("once more", "failed", day(0), "--recording", self.root / "tapes-0", code=3)

    def test_a_file_that_crosses_the_days_edge_is_no_fault(self):
        self.freeze()
        self.tape(0, (-3, 9), (9, 27))
        self.assertNotIn("Hole", self.works(*self.checking(0)))
        # Before the day, and a file that starts after it ends: only the first is a fault.
        self.tape(1, (-5, -4), (-3, 24))
        code, _, errors = self.run_command(*self.checking(1))
        self.assertEqual(code, 1)
        self.assertIn("frames-0.jsonl lies outside the day", errors)
        self.assertNotIn("starts before", errors)

    def test_sealed_days_without_a_passed_check_are_not_scored(self):
        self.ready_to_look()
        before = self.ledger.read_text()
        for number, words in ((1, ["tuning"]), (1, ["look", 4]), (3, ["look", 4])):
            self.ledger.write_text("".join(line for line in before.splitlines(True)
                                           if not ("\trecording\t" in line and day(number) in line)))
            self.refused(f"{day(number)}: its recording has not passed its check", *words)
        self.ledger.write_text(before)
        self.works("look", 4)

    def test_recorded_files_that_overlap_or_cannot_be_read_are_named(self):
        self.freeze()
        folder = self.tapes(0)
        (folder / "frames-1.jsonl.gz").write_bytes((folder / "frames-0.jsonl.gz").read_bytes())
        self.list_tapes(0)
        self.check_finds("frames-1.jsonl.gz starts before the end of frames-0.jsonl.gz")
        words = self.checking(0)
        shutil.rmtree(folder)
        code, _, errors = self.run_command(*words)
        self.assertEqual(code, 1)
        self.assertRegex(errors, "cannot read the recording")

    def test_holes_between_recorded_files_are_named(self):
        self.freeze()
        folder = self.tapes(0)
        late = [{"v": 1, "now_utc": START + 15 * 3_600_000}, {"v": 1, "now_utc": START + 23 * 3_600_000}]
        (folder / "frames-1.jsonl.gz").write_bytes(gzip.compress("".join(json.dumps(line) + "\n" for line in late).encode()))
        self.list_tapes(0)
        out = self.works(*self.checking(0))
        self.assertIn("Hole of 180.0 minutes between frames-0.jsonl.gz and frames-1.jsonl.gz\n"
                      "Hole of 60.0 minutes between frames-1.jsonl.gz and the day's end\ndone\n", out)
        self.works(*self.sealing(0))
        self.whole_day(1)
        self.assertIn("Recorded hours of 24: 2030-01-01T00:00:00Z 20.0, 2030-01-02T00:00:00Z 24.0\n", self.works("tuning"))

    # Whether the recording covers the day

    def names(self, *quarters, coins=(A, B)):
        return [ticker(series, opening(0, quarter)) for quarter in quarters for series in coins]

    def not_covered(self, hours, named, **lists):
        """Refused before anything is noted, with exactly these quarter hours named: {coin: quarters}."""
        self.tape(0, *hours)
        errors = self.refused("not covered and not on the lost list", *self.checking(0, quarters=96, **lists))
        for series in (A, B):
            times = [SCORER["stamp"](opening(0, quarter)) for quarter in named.get(series, ())]
            self.assertEqual(f"{series}: not covered and not on the lost list: {', '.join(times)}" in errors, bool(times), errors)
            self.assertEqual(series in errors, bool(times), errors)
        self.assertEqual(sum(map(len, named.values())), errors.count("2030-01-01T") - 1)
        self.assertEqual(self.notes("day") + self.notes("recording") + self.notes("failed"), [])
        self.assertEqual(list((self.root / "sealed").iterdir()), [])

    def too_little(self, hours, why, **lists):
        """Refused as a fault of the recording: the lists are fixed and the day stays closed."""
        self.tape(0, *hours)
        code, out, errors = self.run_command(*self.checking(0, **{"quarters": 96} | lists))
        self.assertEqual(code, 1, errors)
        self.assertRegex(errors, why)
        self.assertNotIn("done", out)
        for secret in ("777", "won", "yes", "net", "ratio"):
            self.assertNotIn(secret, errors.replace(str(self.root), ""))
        self.assertEqual((len(self.notes("day")), len(self.notes("recording"))), (1, 1))
        self.not_sealed(0, why)
        return errors

    def covered(self, hours, **lists):
        self.tape(0, *hours)
        self.works(*self.checking(0, quarters=96, **lists))
        self.works(*self.sealing(0))

    def test_one_recorded_second_does_not_make_a_day(self):
        self.freeze()
        second = [(-3, 1 / 3600)]
        self.not_covered(second, {A: range(96), B: range(96)})
        self.too_little(second, "KXBTC15M: 0 of 96 listed quarter hours are covered", lost=self.names(*range(96)))

    def test_a_hole_at_the_days_start_is_named(self):
        self.freeze()
        self.not_covered([(1, 24)], {A: range(4), B: range(4)})
        self.covered([(1, 24)], lost=self.names(*range(4)))

    def test_a_hole_in_the_middle_of_the_day_is_named(self):
        self.freeze()
        # From 05:06 to 06:03: every quarter hour it touches counts, not only the whole ones.
        hole = [(0, 5.1), (6.05, 24)]
        self.not_covered(hole, {A: range(20, 25), B: range(20, 25)})
        self.not_covered(hole, {B: [22]}, lost=[*self.names(20, 21, 23, 24), *self.names(22, coins=[A])])
        self.covered(hole, lost=self.names(*range(20, 25)))

    def test_a_hole_at_the_days_end_is_named(self):
        self.freeze()
        self.not_covered([(0, 23)], {A: range(92, 96), B: range(92, 96)})
        self.covered([(0, 23)], lost=self.names(*range(92, 96)))

    def test_exactly_the_allowed_number_may_be_missing_and_one_more_is_refused(self):
        # 75 percent of 96 are 72, so 24 quarter hours may be missing: six hours.
        for hours, missing in (([(0, 6), (12.1, 24)], range(24, 49)), ([(0, 6), (12, 24)], range(24, 48))):
            self.setUp()
            self.freeze()
            if len(missing) == 24:
                self.covered(hours, lost=self.names(*missing))
            else:
                errors = self.too_little(hours, "KXBTC15M: 71 of 96 listed quarter hours are covered", lost=self.names(*missing))
                self.assertIn("KXETH15M: 71 of 96", errors)

    def test_a_closure_does_not_count_against_the_day(self):
        self.freeze()
        closed = self.names(*range(20, 28))
        # Three minutes before the closure cost the quarter hour they lie in, and nothing of the closure.
        self.not_covered([(0, 4.95), (7, 24)], {A: [19], B: [19]}, skip=closed)
        # Eighteen seconds on each side of it are no hole, as between any two files. The files cross the day's edges.
        self.covered([(-3, 4.995), (7.005, 27)], skip=closed)

    def test_the_share_is_of_the_listed_quarter_hours(self):
        # 88 are listed and 66 must be covered. Of all 96, the 65 here and the 8 of the closure would be enough.
        closed = self.names(*range(20, 28))
        self.freeze()
        self.too_little([(0, 5), (12.6, 24)], "KXBTC15M: 65 of 88", skip=closed, lost=self.names(*range(28, 51)))
        self.setUp()
        self.freeze()
        self.covered([(0, 5), (12.5, 24)], skip=closed, lost=self.names(*range(28, 50)))

    def test_one_coin_below_its_share_is_enough(self):
        self.freeze()
        errors = self.too_little([(0, 1.25), (2, 24)], "KXETH15M: 5 of 8 listed quarter hours are covered",
                                 skip=self.names(*range(8, 96), coins=[B]), lost=self.names(5, 6, 7))
        self.assertNotIn("KXBTC15M", errors)

    def test_a_day_that_is_never_covered_is_left_out_like_any_lasting_fault(self):
        self.freeze()
        hours, lost = [(0, 6), (12.1, 24)], self.names(*range(24, 49))
        self.too_little(hours, "71 of 96", lost=lost)
        words = ["failed", day(0), "--recording", self.root / "tapes-0"]
        self.assertEqual(self.run_command(*words)[0], 3)
        self.assertEqual(self.run_command(*words)[0], 1)
        self.assertEqual(self.run_command(*self.checking(0, quarters=96, lost=lost))[0], 1)
        code, _, errors = self.run_command(*words)
        self.assertEqual(code, 4)
        self.assertRegex(errors, "71 of 96.*left out for every idea")

    def test_a_damaged_or_missing_copy_is_still_only_a_fault_of_the_copy(self):
        self.freeze()
        self.not_covered([(0, 12), (13, 24)], {A: range(48, 52), B: range(48, 52)})
        words = self.checking(0, quarters=96, lost=self.names(*range(48, 52)))
        path = self.root / "tapes-0/frames-1.jsonl"
        whole = path.read_bytes()
        for change in (path.unlink, lambda: path.write_bytes(whole.splitlines(True)[0])):
            change()
            code, _, errors = self.run_command(*words)
            self.assertEqual(code, 1)
            self.assertNotIn("covered", errors)
            self.assertEqual(len(self.notes("day")), 1)
            path.write_bytes(whole)
        self.works(*words)
        self.works(*self.sealing(0))

    def test_a_list_that_lacks_a_recorded_file_is_not_fixed(self):
        self.freeze()
        self.tape(0, (0, 12), (12, 24))
        right, listed = self.checking(0, quarters=96), self.root / "tapes-0.txt"
        whole = listed.read_text()
        listed.write_text(whole.splitlines(True)[0])
        self.change_result(0, lambda said: said["recorded"].pop())
        self.refused("KXBTC15M: not covered and not on the lost list: 2030-01-01T12:00:00Z", *right)
        self.assertEqual(self.notes("day"), [])
        listed.write_text(whole)
        self.works(*self.checking(0, quarters=96))

    # The day check's result

    def not_judged(self, why, change, **lists):
        """Refused because of the result, with nothing noted or stored."""
        words = self.checking(0, **lists)
        self.change_result(0, change)
        code, out, errors = self.run_command(*words)
        self.assertEqual((code, out), (1, ""), errors)
        self.assertRegex(errors, why)
        self.assertEqual(self.notes("day") + self.notes("recording") + self.notes("failed"), [])
        self.assertEqual(list((self.root / "sealed").iterdir()), [])
        self.refused("was not checked before its replay", *self.sealing(0))

    def test_a_day_without_a_result_is_refused(self):
        self.freeze()
        words = self.checking(0)
        at = words.index("--result")
        self.refused("a good day needs --markets, --result", *words[:at], *words[at + 2:])
        path = self.root / "result-0.json"
        for text in (None, "{", "[]", "[1]", '"good"', "null", "\xff"):
            path.unlink() if text is None else path.write_text(text, encoding="latin-1")
            self.refused("no result of a day check", *words)
        self.assertEqual(self.notes("day"), [])
        self.works(*self.checking(0))

    def test_only_a_final_good_result_counts(self):
        self.freeze()
        for verdict in ("bad", "cannot tell", "not finished", "GOOD", True):
            self.not_judged("does not say that the day is good", lambda said: said.update(verdict=verdict))
            self.not_judged("does not say that the day is good", lambda said: said["series"][B].update(verdict=verdict))
        for final in (False, "true", 1, None):
            self.not_judged("is provisional", lambda said: said.update(final=final))
        self.works(*self.checking(0))

    def test_a_result_of_another_day_is_refused(self):
        self.freeze()
        for other in (day(1), day(-1), "2030-01-01"):
            self.not_judged("is of another day", lambda said: said.update(day=other))

    def test_a_result_of_another_recording_is_refused(self):
        self.freeze()
        for change in (lambda said: said["recorded"][1].update(sha256="a" * 64), lambda said: said["recorded"][1].update(bytes=7),
                       lambda said: said["recorded"][1].update(name="frames-9.jsonl.gz"), lambda said: said["recorded"].pop(),
                       lambda said: said["recorded"].append(said["neighbours"][0]), lambda said: said.update(recorded=[]),
                       lambda said: said["neighbours"].append(said["recorded"].pop())):
            self.not_judged("is of another recording", change)
        for change in (lambda said: said["recorded"].append(said["recorded"][0]), lambda said: said["recorded"][0].update(bytes=[])):
            self.not_judged("is not in the form", change)

    def test_the_lost_markets_are_exactly_those_of_the_result(self):
        self.freeze()
        lost = self.names(1, 3)
        self.works(*self.checking(0, lost=lost))
        markets = json.loads(next((self.root / "sealed").glob("*.day")).read_text())["markets"]
        self.assertEqual(sorted(name for name, market in markets.items() if market["lost"]), sorted(lost))
        # One fewer, one more: another result, which the day no longer takes.
        for other in (lost[:-1], [*lost, *self.names(2, coins=[A])]):
            self.refused("was checked with other lists", *self.checking(0, lost=other))
        with self.assertRaises(SystemExit) as end:
            self.run_command(*self.checking(0, lost=lost), "--lost", self.root / "markets-0.txt")
        self.assertEqual(end.exception.code, 2)

    def test_a_lost_list_that_does_not_add_up_is_refused(self):
        """An empty list counts only if every listed quarter hour was covered."""
        self.freeze()
        lost = self.names(1, 3)
        for change in (lambda said: [market.update(lost=False) for market in said["series"][A]["markets"]],
                       lambda said: said["series"][A]["markets"][1].update(lost=False),
                       lambda said: said["series"][A]["markets"][2].update(lost=True),
                       lambda said: said["series"][A].update(covered=4), lambda said: said["series"][A].update(covered="2")):
            self.not_judged("do not add up", change, lost=lost)
        for change in (lambda said: said["series"][A].pop("markets"), lambda said: said["series"][A].update(markets=None),
                       lambda said: said["series"][A]["markets"].append(said["series"][A]["markets"][0]),
                       lambda said: said["series"][A]["markets"][0].pop("lost"), lambda said: said["series"][A]["markets"][0].update(lost="no"),
                       lambda said: said["series"].update({A: None}),
                       lambda said: said.pop("neighbours"), lambda said: said.update(strange=1), lambda said: said.update(format="day_result_2")):
            self.not_judged("is not in the form", change, lost=lost)
        self.not_judged("does not say that the day is good", lambda said: said["series"].pop(B))
        self.works(*self.checking(0, lost=lost))

    def other_markets(self, source, change):
        """Refused: only `source` names a market of B at the third quarter hour."""
        words = self.checking(0)
        change()
        errors = self.refused(f"{B}: only .*{source}-0.(txt|json) lists a market at 2030-01-01T00:30:00Z", *words)
        self.assertNotIn(A, errors)
        self.assertEqual(self.notes("day") + self.notes("recording"), [])
        self.assertEqual(list((self.root / "sealed").iterdir()), [])

    def test_a_market_missing_from_the_markets_list_is_refused(self):
        self.freeze()
        path, name = self.root / "markets-0.txt", ticker(B, opening(0, 2))
        self.other_markets("result", lambda: path.write_text("".join(
            line for line in path.read_text().splitlines(True) if name not in line)))

    def test_a_market_that_only_the_markets_list_names_is_refused(self):
        self.freeze()

        def fewer(said):
            del said["series"][B]["markets"][2]
            said["series"][B]["covered"] -= 1
        self.other_markets("markets", lambda: self.change_result(0, fewer))

    def test_a_market_with_another_name_or_time_is_refused(self):
        self.freeze()
        for change in (dict(market=ticker(A, opening(0, 2))), dict(market=None), dict(opens=day(0))):
            self.not_judged(f"{B}: only .*result-0.json lists a market at", lambda said: said["series"][B]["markets"][2].update(change))

    def test_missed_quarter_hours_cannot_be_left_out_of_the_markets_list(self):
        """A badly covered day would pass: what the recording missed is not in the list at all."""
        self.freeze()
        self.tape(0, (0, 6), (18, 24))
        missed = range(24, 72)
        words = self.checking(0, quarters=96, skip=self.names(*missed))
        self.judge(0, self.names(*range(96)), self.names(*missed))
        self.refused("KXBTC15M: only .*result-0.json lists a market at 2030-01-01T06:00:00Z, ", *words)
        self.assertEqual(self.notes("day"), [])

    def test_a_coin_the_round_does_not_trade_needs_no_markets(self):
        for idea in self.ideas.values():
            del idea[B]
        self.save_settings()
        self.freeze()
        words = self.checking(0, skip=self.names(*range(4), coins=[B]))
        self.change_result(0, lambda said: said["series"].update({B: {"verdict": "good", "covered": 0, "markets": [
            {"market": self.names(1, coins=[B])[0], "opens": SCORER["stamp"](opening(0, 1)), "lost": True}]}}))
        self.works(*words)

    def test_the_results_checksum_is_noted_and_never_changes(self):
        self.freeze()
        words = self.checking(0)
        self.works(*words)
        path = self.root / "result-0.json"
        self.assertEqual(self.notes("day")[0]["result_sha256"], hashlib.sha256(path.read_bytes()).hexdigest())
        whole = path.read_text()
        path.write_text(whole + "\n")
        self.refused("was checked with other lists.*never changed", *words)
        path.write_text(whole)
        self.works(*words)
        self.assertEqual(len(self.notes("day")), 1)
        self.works(*self.sealing(0))

    def test_a_silence_inside_a_file_is_left_out_by_the_result(self):
        """`check` does not see it itself. The result names more lost quarter hours than the holes do."""
        self.freeze()
        self.tape(0, (0, 24))
        self.works(*self.checking(0, quarters=96, lost=self.names(40, 41)))
        self.works(*self.sealing(0))

    def bad(self, *coins):
        """Every market of these coins is lost, and the day is bad."""
        def change(said):
            said["verdict"] = "bad"
            for coin in coins:
                said["series"][coin].update(verdict="bad", covered=0)
                for market in said["series"][coin]["markets"]:
                    market["lost"] = True
        return change

    def test_many_short_gaps_are_refused_if_the_day_check_says_bad(self):
        """`check` finds no hole in gaps of under a minute, however many: only the result can refuse such a day."""
        self.freeze()
        edges = [0, *(quarter / 4 + 0.1 for quarter in range(95)), 24]
        self.tape(0, *((since + 59 / 3600 * (since > 0), to) for since, to in zip(edges, edges[1:])))
        for path in (self.root / "tapes-0").iterdir():  # in the order of their times
            path.rename(path.with_name(f"frames-{int(path.stem.split('-')[1]):03}.jsonl"))
        self.list_tapes(0)
        self.not_judged("does not say that the day is good", self.bad(A, B), quarters=96)
        self.assertNotIn("Hole", self.works(*self.checking(0, quarters=96)))  # with a good result nothing refuses it

    def test_a_recording_of_one_coin_is_refused_if_the_day_check_says_bad(self):
        """`check` does not look at which coin a recorded line is of: only the result tells."""
        self.freeze()
        lines = [{"v": 1, "now_utc": START, "series": A}, {"v": 1, "now_utc": START + DAY, "series": A}]
        self.tape(0, (0, 24))
        (self.root / "tapes-0/frames-0.jsonl").write_text("".join(json.dumps(line) + "\n" for line in lines))
        self.list_tapes(0)
        self.not_judged("does not say that the day is good", self.bad(B), quarters=96)
        # A result for the recorded coin alone does not do either.
        self.not_judged("does not say that the day is good for KXETH15M", lambda said: said["series"].pop(B), quarters=96)
        self.works(*self.checking(0, quarters=96))  # with a good result nothing refuses it

    def test_a_result_that_misses_a_hole_is_still_refused(self):
        self.freeze()
        self.tape(0, (0, 12), (12.5, 24))
        self.refused("KXBTC15M: not covered and not on the lost list: 2030-01-01T12:15:00Z", *self.checking(
            0, quarters=96, lost=[*self.names(48), *self.names(49, coins=[B])]))
        self.assertEqual(self.notes("day"), [])

    def test_a_lasting_fault_is_counted_with_the_lost_list_of_the_result(self):
        self.freeze()
        self.tape(0, (0, 6), (12.1, 24))
        self.assertEqual(self.run_command(*self.checking(0, quarters=96, lost=self.names(*range(24, 49))))[0], 1)
        for path in self.root.glob("result-*"):
            path.unlink()
        code, _, errors = self.run_command("failed", day(0), "--recording", self.root / "tapes-0")
        self.assertEqual(code, 3)
        self.assertIn("71 of 96", errors)
        self.assertNotIn("lost list", errors)

    def test_a_result_without_the_mark_of_the_settings_is_refused(self):
        self.freeze()
        for reading in ("invented", "invented;", "", "blue-heron", "invented; grey-heron", "invented; blue-heron-2", "invented; old blue-heron",
                        "invented; blue", "invented; Blue-heron", "invented; blue-heron; more", "blue-heron; invented", None, ["; blue-heron"]):
            self.not_judged("does not carry the mark of the settings.*'; blue-heron'", lambda said: said.update(reading=reading))
        words = self.checking(0)
        self.change_result(0, lambda said: said.update(reading="invented;blue-heron"))  # a space or none
        self.works(*words)

    # No day gets stuck

    def cut(self, number, keep=-8):
        """The day's last file as it was while it was still being written, listed like that. Returns how to finish it."""
        path = self.tapes(number) / "frames-1.jsonl.gz"
        whole = path.read_bytes()
        path.write_bytes(whole[:keep])
        self.list_tapes(number)

        def finish():
            path.write_bytes(whole)
            self.list_tapes(number)
        return finish

    def test_a_list_of_an_unfinished_file_is_not_fixed(self):
        self.freeze()
        finish = self.cut(0)
        self.refused("frames-1.jsonl.gz is cut off at its end. The day is not noted", *self.checking(0))
        self.assertEqual(self.notes("day"), [])
        self.assertEqual(list((self.root / "sealed").iterdir()), [])
        self.refused("was not checked before its replay", *self.sealing(0))
        self.refused("was not checked before its replay", "failed", day(0))
        finish()
        self.refused("no file is still as its latest check found it", "failed", day(0), "--recording", self.root / "tapes-0")
        self.works(*self.checking(0))
        self.works(*self.sealing(0))
        self.assertEqual(self.notes("failed"), [])

    def test_every_damage_of_a_listed_file_is_refused_before_the_day_is_noted(self):
        """After that only the beginning of a file may be replaced, by the whole of it: nothing at all is one too."""
        line = json.dumps({"v": 1, "now_utc": START}) + "\n"
        for data, why in ((b"", None), (b"no gzip", "another size or checksum"), (gzip.compress(b""), "another size or checksum"),
                          (gzip.compress(b"damaged\n"), "does not begin with"),
                          (gzip.compress((line + "damaged\n" + line).encode()), "another size or checksum")):
            with self.subTest(data=data):
                self.setUp()
                self.freeze()
                (self.tapes(0) / "frames-1.jsonl.gz").write_bytes(data)
                self.list_tapes(0)
                self.refused("frames-1.jsonl.gz .*The day is not noted", *self.checking(0))
                self.assertEqual(self.notes("day"), [])
                self.tapes(0)
                if why:
                    self.refused(f"frames-1.jsonl.gz was found damaged.*{why}", *self.checking(0))
                    self.assertEqual(self.notes("day"), [])
                else:
                    self.works(*self.checking(0))

    def test_an_unfinished_file_without_a_whole_line_may_be_finished(self):
        for counted in (False, True):
            for keep in (0, 2, 10, 30):
                with self.subTest(counted=counted, keep=keep):
                    self.setUp()
                    self.freeze()
                    finish = self.cut(0, keep)
                    self.refused("frames-1.jsonl.gz .*The day is not noted", *self.checking(0))
                    if counted:
                        self.refused("once more", "failed", day(0), "--recording", self.root / "tapes-0", code=3)
                    path = self.root / "tapes-0/frames-1.jsonl.gz"
                    path.unlink()
                    self.list_tapes(0)
                    self.refused("not in the recording list", *self.checking(0))
                    finish()
                    self.works(*self.checking(0))
                    self.works(*self.sealing(0))

    def test_a_lasting_damage_of_the_original_still_costs_the_day(self):
        """The round goes on past a day that was never noted: later days are sealed, tuned and looked at."""
        self.freeze()
        self.cut(0)
        words = ["failed", day(0), "--recording", self.root / "tapes-0"]
        self.refused("was not checked", *words)
        self.refused("The day is not noted", *self.checking(0))
        self.refused("frames-1.jsonl.gz is cut off at its end.*once more", *words, code=3)
        self.refused("already counted.*check", *words)
        self.whole_day_waits(1)
        self.refused("The day is not noted", *self.checking(0))
        self.refused("left out for every idea", *words, code=4)
        self.assertEqual((len(self.notes("failed")), self.notes("day")[0]["day"]), (2, day(1)))
        self.refused("left out, and stays out", *words)
        self.works(*self.sealing(1))
        self.whole_day(2)
        out = self.works("tuning")
        self.assertIn("Days: 2, 2030-01-02T00:00:00Z to", out)
        self.assertIn("Left out: 2030-01-01T00:00:00Z: the recording does not pass its check: frames-1.jsonl.gz is cut off", out)
        for number in (3, 4):
            self.whole_day(number, ideas=["one", "two"])
        self.works("look", 4)

    def whole_day_waits(self, number):
        self.works(*self.checking(number))
        self.refused("2030-01-01T00:00:00Z comes before .* and was not checked", *self.sealing(number))

    def test_damage_counted_once_does_not_cost_the_day_if_the_next_copy_is_whole(self):
        self.freeze()
        finish = self.cut(0)
        self.refused("The day is not noted", *self.checking(0))
        self.refused("once more", "failed", day(0), "--recording", self.root / "tapes-0", code=3)
        finish()
        self.works(*self.checking(0))
        self.works(*self.sealing(0))

    def test_a_damaged_day_that_its_own_check_then_calls_bad_can_be_noted_as_bad(self):
        self.freeze()
        finish = self.cut(0)
        self.refused("The day is not noted", *self.checking(0))
        self.refused("once more", "failed", day(0), "--recording", self.root / "tapes-0", code=3)
        finish()
        words = self.checking(0)
        self.change_result(0, self.bad(A))
        self.refused("does not say that the day is good", *words)
        self.works("check", day(0), "--bad", "too many lost")

    def after_damage(self, damage, change, why, whole_passes=True):
        """The day is refused for `damage`. After that, and after one counted fault, lists of the files as `change` leaves
        them are refused, and both ways out stay open: the fault of the original counts twice, or a whole copy passes."""
        for counted in (False, True):
            for way in ("left out", "whole copy")[:1 + whole_passes]:
                with self.subTest(counted=counted, way=way):
                    self.setUp()
                    path = self.root / "tapes-0/frames-1.jsonl.gz"
                    self.freeze()
                    self.tapes(0)
                    whole = path.read_bytes()
                    self.whole = whole
                    path.write_bytes(damaged := damage(whole))
                    self.list_tapes(0)
                    words = ["failed", day(0), "--recording", self.root / "tapes-0"]
                    self.refused("The day is not noted", *self.checking(0))
                    if counted:
                        self.refused("once more", *words, code=3)
                    change(path, damaged)
                    self.list_tapes(0)
                    before = self.ledger.read_text()
                    self.refused(f"frames-1.jsonl.gz was found damaged.*{why}.*Nothing is noted.*--bad", *self.checking(0))
                    self.assertEqual(self.ledger.read_text(), before)
                    self.assertEqual(list((self.root / "sealed").iterdir()), [])
                    path.write_bytes(whole if way == "whole copy" else damaged)
                    self.list_tapes(0)
                    if way == "whole copy":
                        self.works(*self.checking(0))
                        self.works(*self.sealing(0))
                        continue
                    for code in (4,) if counted else (3, 4):
                        self.refused("The day is not noted", *self.checking(0))
                        if not whole_passes and code == 4:
                            path.write_bytes(whole)  # nor is a copy taken that looks whole
                            self.list_tapes(0)
                            self.refused("frames-1.jsonl.gz was found damaged.*another size or checksum", *self.checking(0))
                            path.write_bytes(damaged)
                            self.list_tapes(0)
                        self.refused("frames-1.jsonl.gz", *words, code=code)
                    self.assertEqual(self.notes("day"), [])

    def text_of(self, data):
        return zlib.decompressobj(31).decompress(data)

    def test_a_damaged_file_cannot_be_dropped_from_the_lists(self):
        self.after_damage(lambda whole: whole[:-8], lambda path, _: path.unlink(), "not in the recording list")

    BAD_LINE = b'{"v": 1, "now_utc": xxxxxxxxxxxxx}\n'

    def garble(self, whole, level=9):
        first, second = self.text_of(whole).splitlines(True)
        return gzip.compress(first + self.BAD_LINE + second, level, mtime=0)

    def mend(self, damaged, level, line=b""):
        return gzip.compress(self.text_of(damaged).replace(self.BAD_LINE, line), level, mtime=0)

    def test_a_damaged_file_cannot_be_shortened(self):
        """Neither by what follows the damage nor by the damaged line alone."""
        self.after_damage(lambda whole: whole[:-8], lambda path, damaged: path.write_bytes(
            gzip.compress(self.text_of(damaged).splitlines(True)[0], mtime=0)), "does not begin with")
        self.after_damage(self.garble, lambda path, damaged: path.write_bytes(self.mend(damaged, 9)),
                          "another size or checksum", whole_passes=False)

    def test_a_damaged_line_cannot_be_cut_out_by_packing_a_larger_file(self):
        def change(path, damaged):
            path.write_bytes(self.mend(damaged, 0))
            self.assertGreater(path.stat().st_size, len(damaged))
        self.after_damage(self.garble, change, "another size or checksum", whole_passes=False)

    def test_a_damaged_line_cannot_be_edited_at_the_same_size(self):
        def change(path, damaged):
            at = json.loads(self.text_of(damaged).splitlines()[0])["now_utc"]
            path.write_bytes(self.mend(damaged, 0, self.BAD_LINE.replace(b"x" * 13, b"%d" % at)))
            self.assertEqual(path.stat().st_size, len(damaged))
        self.after_damage(lambda whole: self.garble(whole, 0), change, "another size or checksum", whole_passes=False)

    def test_a_cut_file_with_earlier_damage_cannot_be_finished(self):
        self.after_damage(lambda whole: self.garble(whole)[:-8], lambda path, _: path.write_bytes(
            self.garble(self.whole)), "another size or checksum", whole_passes=False)

    def test_damage_found_in_two_files_or_in_a_second_check_stays_fixed(self):
        for together in (False, True):
            with self.subTest(together=together):
                self.setUp()
                self.freeze()
                self.tapes(0)
                paths = [self.root / f"tapes-0/frames-{part}.jsonl.gz" for part in (0, 1)]
                whole = [path.read_bytes() for path in paths]
                damaged = [gzip.compress(self.text_of(data).splitlines(True)[0] + self.BAD_LINE +
                                         self.text_of(data).splitlines(True)[1]) for data in whole]
                if not together:
                    paths[0].write_bytes(damaged[0])
                    self.list_tapes(0)
                    self.refused("frames-0.jsonl.gz has 1 unreadable line", *self.checking(0))
                for path, data in zip(paths, damaged):
                    path.write_bytes(data)
                self.list_tapes(0)
                self.refused("frames-1.jsonl.gz has 1 unreadable line", *self.checking(0))
                before = self.ledger.read_text()
                # Also while the other file is still damaged, which would be a fault to write down.
                for mended in ((0,), (1,), (0, 1)):
                    for part, path in enumerate(paths):
                        path.write_bytes(whole[part] if part in mended else damaged[part])
                    self.list_tapes(0)
                    errors = self.refused("another size or checksum", *self.checking(0))
                    self.assertEqual([part for part in (0, 1) if f"frames-{part}.jsonl.gz was found" in errors], list(mended))
                    self.assertEqual(self.ledger.read_text(), before)
                for path, data in zip(paths, damaged):
                    path.write_bytes(data)
                self.list_tapes(0)
                for code in (3, 4):
                    self.refused("The day is not noted", *self.checking(0))
                    self.refused("frames-0", "failed", day(0), "--recording", self.root / "tapes-0", code=code)

    def test_a_cut_file_cannot_be_packed_anew(self):
        """The repaired file is larger than the cut one, so its size alone does not show it."""
        self.after_damage(lambda whole: whole[:-8], lambda path, damaged: path.write_bytes(
            gzip.compress(self.text_of(damaged), compresslevel=0, mtime=0)), "does not begin with")

    def test_every_file_found_damaged_is_remembered(self):
        """Also one that an earlier check named, and a copy that is not the listed one settles nothing."""
        self.freeze()
        self.tapes(0)
        paths = [self.root / f"tapes-0/frames-{part}.jsonl.gz" for part in (0, 1)]
        whole = [path.read_bytes() for path in paths]
        for path, data in zip(paths, whole):
            path.write_bytes(data[:-8])
            self.list_tapes(0)
            self.refused("The day is not noted", *self.checking(0))
            path.write_bytes(data)
        paths[0].unlink()
        self.list_tapes(0)
        self.refused("frames-0.jsonl.gz was found damaged", *self.checking(0))
        paths[0].write_bytes(whole[0])
        self.list_tapes(0)
        words = self.checking(0)
        paths[0].write_bytes(whole[0][:-1] + b"x")
        self.refused("frames-0.jsonl.gz was found damaged.*not in the folder as it is listed", *words)
        paths[0].write_bytes(whole[0])
        self.works(*words)

    def test_a_file_found_damaged_hides_no_later_fault(self):
        """A longer copy that is cut off too still counts, and so does a fault after the day is noted."""
        for noted in (False, True):
            with self.subTest(noted=noted):
                self.setUp()
                path = self.root / "tapes-0/frames-1.jsonl.gz"
                self.freeze()
                self.tapes(0)
                whole = path.read_bytes()
                path.write_bytes(whole[:-12])
                self.list_tapes(0)
                self.refused("The day is not noted", *self.checking(0))
                path.write_bytes(whole[:-16])
                self.list_tapes(0)
                self.refused("does not begin with.*Nothing is noted", *self.checking(0))
                path.write_bytes(whole if noted else whole[:-8])
                self.list_tapes(0)
                words, why = self.checking(0), "is cut off.*The day is not noted"
                if noted:
                    self.works(*words)
                    path.unlink()
                    why = "frames-1.jsonl.gz is missing.*Nothing is counted"
                for code in (3, 4):
                    status, _, errors = self.run_command(*words)
                    self.assertEqual(status, 1)
                    self.assertRegex(errors, why)
                    self.refused("frames-1.jsonl.gz", "failed", day(0), "--recording", self.root / "tapes-0", code=code)

    def test_a_changed_input_file_is_named_and_the_day_goes_on(self):
        for name in ("markets-0.txt", "result-0.json", "tapes-0.txt"):
            for way in ("put back", "the recording alone"):
                with self.subTest(name=name, way=way):
                    self.setUp()
                    self.freeze()
                    mend = self.spoil(0)
                    words = self.checking(0, lost=self.names(1))
                    self.assertEqual(self.run_command(*words)[0], 1)
                    path = self.root / name
                    whole = path.read_text()
                    path.write_text(whole + "\n")
                    mend()
                    errors = self.refused("was checked with other lists.*never changed.*byte for byte.*--recording alone", *words)
                    self.assertEqual([other for other in ("markets-0.txt", "result-0.json", "tapes-0.txt") if other in errors], [name])
                    if way == "put back":
                        path.write_text(whole)
                    else:
                        words = ["check", day(0), "--recording", self.root / "tapes-0"]
                    self.assertIn(f"{day(0)}: {A} 4 markets listed, 1 lost\n", self.works(*words))
                    self.assertEqual(len(self.notes("day")), 1)
                    self.works(*self.sealing(0))

    def test_the_recording_alone_is_checked_as_strictly(self):
        self.freeze()
        words = ["check", day(0), "--recording", self.tapes(0)]
        self.refused("a good day needs --markets", *words)
        self.works(*self.checking(0))
        self.refused("a good day needs --markets", *self.checking(0)[:4], *words[2:])
        mend = self.spoil(0)
        self.assertEqual(self.run_command(*words)[0], 1)
        self.not_sealed(0, "another checksum")
        mend()
        # A new, good result with other lost markets changes nothing of what the first check stored.
        self.checking(0, lost=self.names(2))
        self.assertIn("4 markets listed, 0 lost", self.works(*words))
        self.works("check", day(1), "--bad", "too many lost")
        self.refused("noted as bad", "check", day(1), "--recording", self.root / "tapes-0")

    def test_a_damaged_store_of_the_lists_is_mended_by_the_same_lists(self):
        self.freeze()
        self.works(*self.checking(0))
        store = next((self.root / "sealed").glob("*.day"))
        store.write_text("damaged")
        self.refused("lists of .* were changed", *self.sealing(0))
        self.refused("lists of .* were changed", "check", day(0), "--recording", self.root / "tapes-0")
        self.works(*self.checking(0))
        self.works(*self.sealing(0))

    def looked_at(self, *days):
        with self.ledger.open("a") as file:
            file.write("now\tscore-round\tother\tlook\t" + json.dumps({"days": [*map(day, days)]}) + "\n")

    def test_a_day_looked_at_in_another_round_is_never_taken_and_never_stuck(self):
        self.freeze()
        mend = self.spoil(0)
        self.check_finds("another checksum")  # noted, not passed
        self.works(*self.checking(1))  # noted and passed
        self.looked_at(0, 1, 2)
        mend()
        words = ["failed", day(0), "--recording", self.root / "tapes-0"]
        for code in (3, 4):
            self.check_finds("already looked at in another round")
            self.not_sealed(0, "already looked at") if code == 3 else None
            self.refused("already looked at in another round", *words, code=code)
        self.refused("already looked at", *self.checking(1))
        self.refused("never changed", "check", day(1), "--bad", "x")
        self.works(*self.sealing(1))
        self.refused("already looked at.*--bad", *self.checking(2))
        self.works("check", day(2), "--bad", "looked at elsewhere")

    def test_a_passed_day_whose_replay_failed_is_not_stuck_after_another_rounds_look(self):
        """Two replays that give no file must be countable: the second needs a new check."""
        self.freeze()
        self.works(*self.checking(0))
        self.refused("once more", "failed", day(0), code=3)
        self.looked_at(0)
        self.refused("already counted.*check", "failed", day(0))
        self.works(*self.checking(0))
        self.refused("left out for every idea", "failed", day(0), code=4)

    @contextlib.contextmanager
    def unreadable(self, name="frames-1.jsonl.gz"):
        """As if the system could not read this file."""
        digest, unpack = SCORER["digest"], gzip.open

        def no_digest(path, *size):
            if Path(path).name == name:
                raise SCORER["Refused"](f"cannot read {path}: a read error")
            return digest(path, *size)

        def no_unpack(path, *rest, **more):
            if Path(path).name == name:
                raise OSError("a read error")
            return unpack(path, *rest, **more)
        with mock.patch.dict(SCORER["check"].__globals__, digest=no_digest), mock.patch("gzip.open", no_unpack):
            yield

    def test_an_unreadable_listed_file_is_refused_before_the_day_is_noted(self):
        self.freeze()
        words = self.checking(0)
        with self.unreadable():
            self.refused("frames-1.jsonl.gz cannot be read. The day is not noted", *words)
            self.assertEqual(self.notes("day"), [])
            self.refused("frames-1.jsonl.gz cannot be read.*once more", "failed", day(0), "--recording", self.root / "tapes-0", code=3)
        self.works(*words)

    def test_an_unreadable_file_cannot_be_swapped(self):
        """But it can be counted for as long as it cannot be read."""
        for counted in (False, True):
            with self.subTest(counted=counted):
                self.setUp()
                path, words = self.root / "tapes-0/frames-1.jsonl.gz", ["failed", day(0), "--recording", self.root / "tapes-0"]
                self.freeze()
                self.tapes(0)
                whole = path.read_bytes()
                path.write_bytes(self.garble(whole))
                self.list_tapes(0)
                with self.unreadable():
                    self.refused("cannot be read. The day is not noted", *self.checking(0))
                    if counted:
                        self.refused("once more", *words, code=3)
                path.write_bytes(gzip.compress(self.text_of(whole), 0))
                self.list_tapes(0)
                self.refused("frames-1.jsonl.gz was found damaged.*another size or checksum", *self.checking(0))
                path.write_bytes(self.garble(whole))
                self.list_tapes(0)
                with self.unreadable():
                    for code in (4,) if counted else (3, 4):
                        self.refused("cannot be read. The day is not noted", *self.checking(0))
                        self.refused("frames-1.jsonl.gz", *words, code=code)

    def test_a_cut_file_cannot_be_swapped_while_it_is_unreadable(self):
        self.freeze()
        self.cut(0)
        self.refused("The day is not noted", *self.checking(0))
        path = self.root / "tapes-0/frames-1.jsonl.gz"
        other = gzip.compress(self.text_of(path.read_bytes()), 0)
        for there in (other + b"x", other):  # with another size, and as it is listed
            path.write_bytes(other)
            self.list_tapes(0)
            words = self.checking(0)
            path.write_bytes(there)
            with self.unreadable():
                self.assertEqual(self.run_command(*words)[0], 1)
            path.write_bytes(other)
            self.refused("does not begin with", *words)
            self.assertEqual(self.notes("day"), [])

    def altered(self, path, cut, inputs):
        """What someone may make of a damaged file, with lists that fit."""
        found, before = {}, path.read_bytes()
        text = self.text_of(cut)
        for name, data in (("dropped", None), ("shortened", gzip.compress(text.splitlines(True)[0], mtime=0)),
                           ("packed anew", gzip.compress(text, compresslevel=0, mtime=0)),
                           ("mended", self.mend(self.garble(before), 0))):
            path.unlink(missing_ok=True) if data is None else path.write_bytes(data)
            self.list_tapes(0)
            self.checking(0)
            found[name] = data, {name: (self.root / name).read_text() for name in inputs}
        path.write_bytes(before)
        self.list_tapes(0)
        self.checking(0)
        return found

    def test_from_every_state_a_day_can_still_be_settled(self):
        """Walks through every state that the commands can reach with good, cut, spoiled and missing copies, with a
        damaged file that was dropped, shortened, mended or packed anew, and with first and changed lists. From each, and without any
        other file, the day can be sealed, left out or noted as bad."""
        self.freeze()
        folder, second = self.tapes(0), self.root / "tapes-0/frames-1.jsonl.gz"
        whole, inputs = second.read_bytes(), ("markets-0.txt", "result-0.json", "tapes-0.txt")
        self.cut(0)
        self.checking(0)
        unfinished = second.read_bytes(), {name: (self.root / name).read_text() for name in inputs}
        second.write_bytes(whole)
        self.list_tapes(0)
        words = self.checking(0)
        lists = {name: (self.root / name).read_text() for name in inputs}
        altered = self.altered(second, unfinished[0], inputs)
        second.write_bytes(spoiled := self.garble(whole))
        self.list_tapes(0)
        self.checking(0)
        damaged = spoiled, {name: (self.root / name).read_text() for name in inputs}
        worlds = {"good": (whole, lists), "cut, listed like that": unfinished,
                  "damaged, listed like that": damaged, "cut": (unfinished[0], lists),
                  "spoiled": (whole[:-1] + b"x", lists), "missing": (None, lists), "finished": (whole, unfinished[1]),
                  **altered,
                  **{f"other {name}": (whole, lists | {name: lists[name] + "\n"}) for name in inputs}}
        recording = ["--recording", folder]
        broken = lambda report: report["recording"].update(skipped_corrupt_lines=1)
        # Only `check` with the lists reads them, and two commands read no recording: the same step is not run again.
        reads = {"check": lambda data, texts: (data, str(texts)), "failed": lambda *_: None, "bad": lambda *_: None}
        commands = {"check": lambda: words, "recording alone": lambda: ["check", day(0), *recording],
                    "failed": lambda: ["failed", day(0)], "failed recording": lambda: ["failed", day(0), *recording],
                    "bad": lambda: ["check", day(0), "--bad", "x"], "seal": lambda: self.sealing(0),
                    "seal broken": lambda: self.sealing(0, self.replay(0, change=broken))}
        store = self.root / "sealed"

        def state():
            """What decides the next step, without times and checksums of replays."""
            round_ = SCORER["Round"](self.settings)
            with round_.file:
                round_.load()
            at, failures = day(0), round_.failures
            return json.dumps([round_.days.get(at), round_.recordings.get(at), at in round_.sealed, len(failures),
                               at not in round_.days and sorted(map(str, round_.damaged.get(at, []))),
                               at in round_.failed_since_check and bool(failures[-1]["replays"]), at in round_.failed_since_check])

        def settled(said):
            noted, _, sealed, failures, *_ = json.loads(said)
            return sealed or failures > 1 or "bad" in (noted or {})
        first = state()
        kept = {first: (self.ledger.read_text(), {})}
        ways, done, todo = {}, {}, [first]
        language = mock.patch.dict(os.environ, LANGUAGE="C")  # spares the search for translations at every command
        language.start()
        self.addCleanup(language.stop)
        while todo:
            at = todo.pop()
            if settled(at):
                continue
            for world, (data, texts) in worlds.items():
                if world in altered and not json.loads(at)[4]:
                    continue  # nothing was found damaged, or the lists are fixed
                ways[at, world] = {}
                for command, line in commands.items():
                    step = at, command, reads.get(command, lambda data, _: data)(data, texts)
                    if step in done:
                        ways[at, world][command] = done[step]
                        continue
                    ledger, files = kept[at]
                    self.ledger.write_text(ledger)
                    for path in store.iterdir():
                        path.unlink()
                    for name, held in files.items():
                        (store / name).write_bytes(held)
                    second.unlink(missing_ok=True) if data is None else second.write_bytes(data)
                    for name, text in texts.items():
                        (self.root / name).write_text(text)
                    self.run_command(*line())
                    after = state()
                    ways[at, world][command] = done[step] = after
                    was, now = json.loads(at), json.loads(after)
                    if was[0]:
                        self.assertEqual(was[0], now[0])  # the lists of a noted day never change, and it is never called bad
                    if now[2]:
                        self.assertEqual(was[1]["faults"], [])  # only a recording that passed is ever sealed
                    if world in altered or was[4] and '"damaged"' in str(was[4]).replace("'", '"'):
                        self.assertTrue(now[0] is None or "bad" in now[0])  # a damaged file is never dropped or repaired
                    if after not in kept:
                        kept[after] = self.ledger.read_text(), {path.name: path.read_bytes() for path in store.iterdir()}
                        todo.append(after)
        self.assertGreater(len(kept), 15)
        self.assertEqual(set(altered), {world for _, world in ways} & set(altered))
        for at, world in ways:
            reached, todo = {at}, [at]
            while todo:
                new = set(ways.get((todo.pop(), world), {}).values()) - reached
                reached |= new
                todo += new
            self.assertTrue(any(map(settled, reached)), f"stuck with the copy '{world}' at {at}")

    # The settings and the real program

    def test_wrong_settings_are_refused(self):
        whole = json.dumps(self.plan)
        for why, change in (
                ("needs exactly", lambda plan: plan.pop("looks")), ("needs exactly", lambda plan: plan.update(strange=1)),
                ("each look needs", lambda plan: plan["looks"].reverse()),
                ("each look needs", lambda plan: plan["looks"][0].pop("drop")),
                ("each look needs", lambda plan: plan["tuning"].update(good_days=4)),
                ("good_days must be above 0", lambda plan: plan["tuning"].update(good_days=0)),
                ("one word", lambda plan: plan.update(round="two words")),
                ("needs exactly", lambda plan: plan.pop("covered_percent")),
                ("covered_percent must be above 0", lambda plan: plan.update(covered_percent=0)),
                ("covered_percent cannot be above 100", lambda plan: plan.update(covered_percent=100.5)),
                ("needs exactly.*result_mark", lambda plan: plan.pop("result_mark")),
                ("result_mark has a wrong value", lambda plan: plan.update(result_mark="")),
                ("result_mark has a wrong value", lambda plan: plan.update(result_mark=" ")),
                ("result_mark has a wrong value", lambda plan: plan.update(result_mark=None)),
                ("pass_windows has a wrong value", lambda plan: plan.update(pass_windows=True)),
                ("leaves out tight-settings.json", lambda plan: plan["ideas"]["one"].update({A: "tight-settings.json"})),
                ("idea one needs one strategy file", lambda plan: plan["ideas"].update(one={})),
                ("two strategy files are the same", lambda plan: plan["ideas"]["one"].update({A: f"{A}/two.json"})),
                ("cannot read .*nowhere.json", lambda plan: plan["ideas"]["one"].update({A: "nowhere.json"})),
                ("on a quarter hour", lambda plan: plan.update(first_day="2030-01-01T00:01:00Z")),
                ("not a time with a time zone", lambda plan: plan.update(first_day="2030-01-01T00:00:00")),
                ("cannot open the rounds file", lambda plan: plan.update(rounds_file="nowhere.tsv")),
                ("nowhere does not exist", lambda plan: plan.update(folder="nowhere"))):
            self.plan = json.loads(whole)
            change(self.plan)
            self.save_settings()
            self.refused(why, "freeze", "--metten", self.metten, "--commit", COMMIT)
        for text in (whole.replace('"two": {', '"one": {'), whole.replace(f'"{B}":', f'"{A}":'),
                     whole.replace('"round":', '"round": "other", "round":')):
            self.assertNotEqual(text, whole)
            self.settings.write_text(text)
            self.refused("is there twice", "freeze", "--metten", self.metten, "--commit", COMMIT)
        self.settings.write_text("{")
        self.refused("not readable JSON", "tuning")

    def test_wrong_words_are_refused(self):
        self.refused("the full commit", "freeze", "--metten", self.metten, "--commit", "abc")
        self.freeze()
        self.refused("a good day needs --markets", "check", day(0))
        self.refused("a bad day needs no lists", *self.checking(0), "--bad", "x")
        nowhere = self.root / "nowhere"
        self.refused("cannot read the list", *self.checking(0)[:3], nowhere, *self.checking(0)[4:])
        self.assertEqual(self.notes("day"), [])
        self.works(*self.checking(0))
        self.refused("not one of the round's", "failed", day(0), "--strategy", self.metten)
        self.works(*self.checking(2))
        self.refused("2030-01-02T00:00:00Z comes before 2030-01-03T00:00:00Z and was not checked", *self.sealing(2))
        self.works(*self.sealing(0))
        again = self.replay(0)
        self.refused("already sealed", *self.sealing(0, again))
        compare = ["compare", "--metten", self.metten, "--commit"]
        self.refused("the full commit", *compare, "abc")
        self.refused("each --day needs its replays", *compare, COMMIT, "--day", day(0))
        self.assertEqual(self.works(*compare, COMMIT, "--day", day(0), again), "same\n")
        broken = self.replay(0, change=lambda report: report["recording"].update(skipped_corrupt_lines=1))
        self.refused("damaged lines", *compare, COMMIT, "--day", day(0), broken)

    @unittest.skipUnless(REAL.is_file(), "needs a built target/release/metten")
    def test_a_real_replay_file_is_understood(self):
        sample = ROOT / "examples/btc15m-reversal-sample.jsonl"
        folder = self.root / "strategies"
        folder.mkdir()
        shutil.copy(ROOT / "examples/learning.json", folder)
        target = self.root / "real.json"
        subprocess.run([REAL, "replay", "--markets-file", target, folder, ROOT / "examples/paper-settings.example.json", sample],
                       check=True, capture_output=True)
        report = SCORER["read_replay"](target)
        file = str(folder / "learning.json")
        files = {"sample": {A: SCORER["digest"](file)}}
        which = SCORER["strategy_of"]([report], files)
        self.assertEqual(which, {file: ("sample", A)})
        recorded = {sample.name: sample.stat().st_size}
        self.assertEqual([said["control_state"] for said in report["strategies"]], ["waiting"])
        self.assertEqual(SCORER["faults_of"]([report], recorded, which, {"sample"}, {"sample"}, files), ([], set(), set()))
        rows = json.loads(target.read_text())["markets"]
        markets = {row["ticker"]: {"open": row["open_utc_ms"], "winner": "unknown"} for row in rows}
        days = {SCORER["stamp"](row["open_utc_ms"] // DAY * DAY) for row in rows}
        found = [trade for at in days for trades in SCORER["trades_of"]([report], which, {"sample"}, at, markets).values()
                 for trade in trades]
        self.assertEqual(len(found), sum(row["contracts_bought"] > 0 for row in rows))
        self.assertGreater(len(found), 0)


TESTS = {"RoundScore": Score, "RoundScoring": RoundScoring}

if __name__ == "__main__":
    unittest.main()
