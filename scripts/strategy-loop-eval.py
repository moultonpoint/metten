#!/usr/bin/env python3
"""Grade candidate strategies on recorded tapes: tune on the earlier ones, gate on the newest."""
import argparse
from datetime import datetime, timezone
from decimal import Decimal
import gzip
import json
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import zlib

MARKET_MS = 900_000
HOLDOUT_FRACTION = 0.3
MIN_TRADES = 30
MAX_FINALISTS = 3
# Interleaved feeds can be recorded slightly out of order across a tape boundary.
OVERLAP_MS = 60_000
OPENED = "holdout-opened.txt"
CUT = "is cut off at its end"
DISCLAIMER = (
    "Replay of recorded paper data. KEEP means eligible for the paper arena only; "
    "it is not evidence of live fills or profitability."
)


def scan_tape(path):
    """Return (earliest frame time, latest frame time, looks synthetic, damage).

    Times are None without frames. Damage says what is wrong with the file, or is None.
    """
    first = last = clock = damage = None
    synthetic = False
    bad, last_is_bad = 0, False
    # A tape cut off by a crash is read up to where it ends, as `metten replay` does.
    try:
        with (gzip.open if path.suffix == ".gz" else open)(path, "rt", encoding="utf-8", errors="replace") as lines:
            for line in lines:
                last_is_bad = True
                try:
                    frame = json.loads(line)
                    # A version 3 line gives its time after the line before it, and its markets only when they
                    # change. An older line leaves out an empty market list.
                    now = clock + frame["n"] if frame.get("v") == 3 else frame["now_utc"]
                    opens = [market["open_utc"] for market in frame.get("markets") or []]
                    if not isinstance(now, int):
                        raise TypeError("not a time")
                    clock = now
                    # Real 15-minute markets open exactly on the quarter hour.
                    # shortcut: misses fixtures with aligned opens, upgrade if recordings gain an origin field.
                    synthetic |= any(open_utc % MARKET_MS for open_utc in opens)
                    first = now if first is None else min(first, now)
                    last = now if last is None else max(last, now)
                    last_is_bad = False
                except (ValueError, KeyError, TypeError, AttributeError, RecursionError):
                    bad += 1
    except EOFError:
        damage = CUT
    except (gzip.BadGzipFile, zlib.error):
        damage = "is damaged, and nothing after the damage can be read"
    # The half line at the end of a cut file is part of the cut.
    cut = last_is_bad and damage in (None, CUT)
    if bad > cut:
        damage = damage if damage not in (None, CUT) else f"has {bad} unreadable line(s)"
    elif cut:
        damage = CUT
    return first, last, synthetic, damage


def split_tapes(recording):
    """Order tapes by recorded time (not file name); the newest fraction is the holdout."""
    if recording.is_dir():
        found = sorted(path for path in recording.iterdir() if path.name.endswith((".jsonl", ".jsonl.gz")))
        paths = [path for path in found if path.name.startswith("frames-")] or found
    else:
        paths = [recording]
    scans = [(path, *scan_tape(path)) for path in paths]
    tapes = sorted((first, path.name, last, path) for path, first, last, *_ in scans if first is not None)
    if not tapes:
        raise ValueError(f"no readable recorded frames in {recording}")
    flags = [f"{path.name} has no readable frames and was left out" for path, first, *_ in scans if first is None]
    synthetic = [path.name for path, _, _, fake, _ in scans if fake]
    newest = tapes[-1][1]
    for path, first, *_, damage in sorted(scans, key=lambda scan: scan[1] or 0):
        if damage and first is not None:
            flags.append(f"{path.name} {damage}: normal for the newest tape" if damage == CUT and path.name == newest
                         else f"DAMAGED: {path.name} {damage}")
    for (*_, end, _), (first, name, *_) in zip(tapes, tapes[1:]):
        if first + OVERLAP_MS < end:
            raise ValueError(f"{name} overlaps an earlier tape in time; remove duplicate or parallel recordings")
    if len(tapes) > 1:
        hole, name = max((first - end, name) for (*_, end, _), (first, name, *_) in zip(tapes, tapes[1:]))
        flags.append(f"Longest hole between tapes: {max(hole, 0) / 60_000:.1f} minutes, before {name}")
    ordered = [path for *_, path in tapes]
    count = 0 if len(ordered) < 2 else max(1, round(len(ordered) * HOLDOUT_FRACTION))
    cut = len(ordered) - count
    if count:
        start = datetime.fromtimestamp(tapes[cut][0] / 1000, timezone.utc)
        hours = sum(last - first for first, _, last, _ in tapes[cut:]) / 3_600_000
        flags.append(f"Holdout: {count} tape(s) starting {start:%Y-%m-%d %H:%M} UTC, {hours:.1f} recorded hours")
    return ordered[:cut], ordered[cut:], synthetic, flags


def candidate_files(directory, settings):
    """Return (candidates, helper files skipped by the same name rule as `metten arena`)."""
    files = [path for path in sorted(directory.iterdir())
             if path.is_file() and path.suffix.lower() == ".json" and path.resolve() != settings.resolve()]
    helpers = [path for path in files if any(word in path.name.lower() for word in ("settings", "scenario"))]
    return [path for path in files if path not in helpers], helpers


def replay(binary, strategies, settings, tapes, work):
    """Replay one window; return its recording details and reports keyed by staged file name."""
    work.mkdir()
    for index, tape in enumerate(tapes):
        (work / f"frames-{index:06}.jsonl{tape.suffix if tape.suffix == '.gz' else ''}").symlink_to(tape.resolve())
    done = subprocess.run([binary, "replay", strategies, settings, work], capture_output=True, text=True)
    # metten exits 1 but still prints its report when every strategy errored.
    if not done.stdout.strip():
        raise ValueError(f"metten replay failed: {done.stderr.strip()}")
    report = json.loads(done.stdout)
    if report["recording"]["files_read"] != len(tapes):
        raise ValueError("a tape disappeared during replay; evaluate a copy of the recordings")
    return report["recording"], {Path(row["strategy_file"]).name: row for row in report["strategies"]}


def metrics(row):
    skips = row["skip_reasons"]
    # Cash change, not settled net: a purchase whose result is missing must count as its full cost.
    net = Decimal(row["ending_cash_usd"]) - Decimal(row["starting_balance_usd"])
    return {
        "net_usd": f"{net:f}",
        "max_drawdown_usd": row["max_drawdown_usd"],
        "filled": row["full_fills"] + row["partial_fills"],
        "attempted": row["attempts"],
        "settled": row["wins"] + row["losses"],
        "unsettled": row["unsettled_markets"],
        "win_rate_pct": row["win_rate_pct"],
        "fees_usd": row["total_fees_usd"],
        "top_skip_reason": min(skips, key=lambda reason: (-skips[reason], reason)) if skips else None,
        "error": row["error"],
    }


def grade(tuning, holdout, synthetic):
    """Return every reason to discard; an empty list means KEEP."""
    reasons = [f"{name} replay error: {window['error']}"
               for name, window in (("tuning", tuning), ("holdout", holdout)) if window and window["error"]]
    if reasons:
        return reasons
    if synthetic:
        reasons.append("synthetic tape")
    if Decimal(tuning["net_usd"]) <= 0:
        reasons.append("tuning net not positive")
    if not holdout:
        return reasons + ["no holdout tape"]
    if holdout["settled"] < MIN_TRADES:
        reasons.append(f"low sample: {holdout['settled']} settled holdout trades, need {MIN_TRADES}")
    if Decimal(holdout["net_usd"]) <= 0:
        reasons.append("holdout net not positive")
    return reasons


def rank_key(row):
    """KEEP first, then tuning results: ordering by holdout would make the holdout a tuning set."""
    tuning = row["tuning"]
    if not tuning or tuning["error"]:
        return (2, 0, 0, row["strategy"])
    return (row["verdict"] == "DISCARD", -Decimal(tuning["net_usd"]), Decimal(tuning["max_drawdown_usd"]), row["strategy"])


def evaluate(binary, candidates, settings, recording, open_holdout=False):
    files, helpers = candidate_files(candidates, settings)
    if not files:
        raise ValueError(f"no candidate strategy JSON files in {candidates}")
    if open_holdout and len(files) > MAX_FINALISTS:
        raise ValueError(f"the holdout opens for at most {MAX_FINALISTS} finalists, found {len(files)}")
    marker = recording / OPENED
    if open_holdout and marker.exists():
        raise ValueError(f"this holdout was already opened, see {marker}; start a new round with newer tapes")
    tuning_tapes, holdout_tapes, synthetic, flags = split_tapes(recording)
    flags += [f"{path.name} was skipped as a settings or scenario file" for path in helpers]
    if synthetic:
        flags.append(f"SYNTHETIC tape, so nothing can be kept: {', '.join(synthetic)}")
    if not holdout_tapes:
        flags.append("Only one tape, so there is no holdout and nothing can be kept")
    rows, staged, windows, results = [], {}, {}, {}
    with tempfile.TemporaryDirectory(prefix="metten-strategy-loop-") as temporary:
        root = Path(temporary)
        strategies = root / "strategies"
        strategies.mkdir()
        for index, path in enumerate(files):
            # A private copy guarantees the validated bytes are the replayed bytes.
            copy = strategies / f"c{index:04}.json"
            shutil.copyfile(path, copy)
            checked = subprocess.run([binary, "validate", copy], capture_output=True, text=True)
            if checked.returncode:
                copy.unlink()
                detail = checked.stderr.strip().splitlines() or ["no detail"]
                rows.append({"strategy": path.name, "verdict": "DISCARD", "tuning": None, "holdout": None,
                             "reasons": [f"rejected by metten validate: {detail[-1]}"]})
            else:
                staged[copy.name] = path.name
        for name, tapes in (("tuning", tuning_tapes), ("holdout", holdout_tapes if open_holdout else [])):
            if tapes and staged:
                recorded, results[name] = replay(binary, strategies, settings, tapes, root / name)
                windows[name] = {"tapes": [tape.name for tape in tapes]} | {
                    key: recorded[key] for key in ("frames_loaded", "skipped_corrupt_lines", "first_utc_ms", "last_utc_ms")}
                if recorded["skipped_corrupt_lines"]:
                    flags.append(f"{name}: {recorded['skipped_corrupt_lines']} corrupt lines skipped")
                if name == "holdout":
                    marker.write_text("\n".join(staged.values()) + "\n", encoding="utf-8")
    for copy, strategy in staged.items():
        tuning = metrics(results["tuning"][copy])
        holdout = metrics(results["holdout"][copy]) if "holdout" in results else None
        if not open_holdout and not tuning["error"]:
            verdict, reasons = "UNGRADED", ["holdout not opened"]
        else:
            reasons = grade(tuning, holdout, synthetic)
            verdict = "DISCARD" if reasons else "KEEP"
        rows.append({"strategy": strategy, "verdict": verdict, "tuning": tuning, "holdout": holdout, "reasons": reasons})
    rows.sort(key=rank_key)
    return {"disclaimer": DISCLAIMER, "flags": flags, "min_trades": MIN_TRADES, "windows": windows, "strategies": rows}


def table(header, rows):
    def line(cells):
        return "| " + " | ".join("—" if c is None else str(c).replace("|", "\\|").replace("\n", " ") for c in cells) + " |"
    return "\n".join([line(header), line(["---"] * len(header)), *map(line, rows)])


def markdown(board):
    parts = ["# Strategy loop scoreboard", board["disclaimer"], *(f"**{flag}**" for flag in board["flags"])]
    parts.append(table(
        ["Rank", "Strategy", "Verdict", "Tuning net $", "Holdout net $", "Why"],
        [[rank, row["strategy"], row["verdict"], (row["tuning"] or {}).get("net_usd"),
          (row["holdout"] or {}).get("net_usd"), "; ".join(row["reasons"]) or "passed every gate"]
         for rank, row in enumerate(board["strategies"], 1)]))
    for name, window in board["windows"].items():
        hours = (window["last_utc_ms"] - window["first_utc_ms"]) / 3_600_000
        parts.append(f"## {name.capitalize()}: {len(window['tapes'])} tape(s), {hours:.1f} hours")
        parts.append(table(
            ["Strategy", "Net $", "Max drawdown $", "Filled/attempted", "Settled", "Unsettled", "Win rate %", "Fees $", "Top skip reason"],
            [[row["strategy"], m["net_usd"], m["max_drawdown_usd"], f"{m['filled']}/{m['attempted']}", m["settled"],
              m["unsettled"], m["win_rate_pct"], m["fees_usd"], m["top_skip_reason"]]
             for row in board["strategies"] if (m := row[name])]))
    return "\n\n".join(parts) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("candidates", type=Path, help="directory of candidate strategy JSON files")
    parser.add_argument("settings", type=Path, help="paper settings JSON")
    parser.add_argument("recording", type=Path, help="one tape (.jsonl.gz or .jsonl) or a directory of rolling tapes")
    parser.add_argument("--metten", type=Path, default=Path("target/release/metten"), help="built metten binary")
    parser.add_argument("--open-holdout", action="store_true", help=f"final grading, for at most {MAX_FINALISTS} finalists")
    parser.add_argument("--out", type=Path, help="directory for scoreboard.json and scoreboard.md")
    args = parser.parse_args()
    # Raise on SIGTERM so subprocess.run kills its replay and the temporary directory is removed.
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    try:
        board = evaluate(args.metten.resolve(), args.candidates, args.settings, args.recording, args.open_holdout)
        if args.out:
            args.out.mkdir(parents=True, exist_ok=True)
            (args.out / "scoreboard.json").write_text(json.dumps(board, indent=2) + "\n", encoding="utf-8")
            (args.out / "scoreboard.md").write_text(markdown(board), encoding="utf-8")
    except (OSError, ValueError) as error:
        sys.exit(f"Strategy loop evaluation failed: {error}")
    print(markdown(board), end="")


if __name__ == "__main__":
    main()
