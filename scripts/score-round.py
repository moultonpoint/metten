#!/usr/bin/env python3
"""Score a round of strategies by days: tune on the first good days, then look at the holdout as planned.

It reads the files of `metten replay --markets-file` (docs/strategies/replay.md) and a private settings file,
which holds every number of the round. It prints no result before the tuning score or a planned look.

  freeze     before the first replay: note the program, the strategy files and the settings
  check      fix a day's lists before its replay, and check its recording against them. A day counts as good only
             with the final, good result of a day check for that day and that recording. The lists never change
             after the first check: keep the lists and the result unchanged, byte for byte. If one of them is lost or
             changed, `check DAY --recording FOLDER` alone goes on with what the first check stored. The recording
             must pass before the day can be sealed or scored; copy it again and repeat the check if it does not. A
             recording of another day is refused before the day is noted, and so is one that misses a listed quarter
             hour which is not on the lost list. So is a listed file that is cut off, damaged or unreadable: then
             list the finished file, or use `failed DAY --recording` if the original has that fault too. From the first
             check that reports the damage until the day is noted, such a file must stay in the list. If it was only
             cut off at its end, the finished file is taken if it begins with the same bytes. With any other damage it
             stays as it was listed, by name, size and checksum: no other copy is taken, not even a whole one, and the
             day can only be counted with `failed DAY --recording` or noted with --bad. So make the list from the
             original's checksums: if only the copy is damaged and the list was made from it, a good day is lost. A
             file that could not be read passes once it can be read and is the listed one
  seal       store a day's replay unseen. Prints only "done" or an error, and removes the replay's files
  failed     count a failure that `seal` cannot see: a replay that gave no file, or, with --recording, a
             recording that does not pass its check however often it is copied. It looks at the recording again
             and counts only a fault it finds. This also works for a day that `check` refused to note because of
             a damaged file. After it, use check again before the day's next replay:
             without that, a second failure is refused as the same one
  compare    does another program give the same trades? Prints only "same" or "different"
  tuning     score the tuning days and name the ideas that go on
  look       score the holdout at a planned number of good days
  resume     go on after a stop, once the person in charge has decided

A DAY is the time it starts, such as 2030-01-01T00:00:00Z, and lasts 24 hours. A market counts in the day it
opens in.

Ends with 0 done; 1 refused or failed, nothing counted; 2 wrong command; 3 the day's replay failed, replay it
once more; 4 it failed again, the day is left out; 5 stop and ask the person in charge. `compare` ends with 1
for "different".

SETTINGS (JSON; paths are taken from the settings file's folder; these numbers are invented)
  {"round": "demo",
   "rounds_file": "rounds.tsv",            an existing text file; every step adds one line
   "folder": "sealed",                     an existing folder for the sealed days
   "replay_settings": "paper.json",        the settings file given to `metten replay`
   "ideas": {"one": {"KXBTC15M": "btc/one.json", "KXETH15M": "eth/one.json"}},
   "first_day": "2030-01-01T00:00:00Z",
   "tuning": {"good_days": 2, "windows_per_trade": 4, "finalists": 1},
   "looks": [{"good_days": 5, "pass": 9.5, "drop": -9}, {"good_days": 8, "pass": 7.5}],
   "pass_windows": 3, "hand_check_over_cents": 50, "covered_percent": 80,
   "result_mark": "blue-heron",            every day's result must carry it, see RESULT
   "stop": {"failed_days_of_one_idea": 3, "days_left_out": 5}}
`good_days` of a look counts the tuning days too. The last look has no "drop". Of each series' listed quarter
hours of a day, `covered_percent` must be covered: no hole touches them. A hole is more than a minute without a
recorded file; a quarter hour in which the series had no market is no part of it. Not seen here: a silence inside a file,
gaps of up to a minute however many they are, and a series that was not recorded. There the day check's result alone counts.

LISTS for `check`, plain text, one item a line, # for a comment:
  --markets         TICKER OPENING_TIME yes|no|unknown   every market listed that day, and its saved final result
  --recording-list  SHA256 BYTES NAME                    the recorded files of that day, finished ones only: a file
                                                         that is still being written changes its size and checksum

RESULT of the day check for `check`, --result, JSON with exactly these names. That check is a program of your own, which
reads every line of the recording. Every number here is invented:
  {"format": "day_result_1", "day": "2030-01-01T00:00:00Z",
   "verdict": "good",                      anything else is refused, for the day and for each series
   "final": true,                          false while anything can still change: provisional, and refused
   "series": {"KXBTC15M": {"verdict": "good", "covered": 1, "markets": [
                {"market": "KXBTC15M-30JAN010015-15", "opens": "2030-01-01T05:00:00Z", "lost": true},
                {"market": "KXBTC15M-30JAN010030-30", "opens": "2030-01-01T05:15:00Z", "lost": false}]}},
   "recorded": [{"name": "frames-1.jsonl.gz", "bytes": 1234, "sha256": "..."}],
   "neighbours": [],                       files of other days that it also read, in the same form; for information
   "reading": "demo; blue-heron",          all that follows the first semicolon must be `result_mark` of the settings
   "day_check_sha256": "..."}              its checksum; for information
`markets` holds every listed quarter hour of the series, and must be the same as in --markets: not one more, not one
fewer. The lost ones count for no idea. They are read from here and nowhere else, and `covered` must be the number of
the others. `recorded` must be the files of --recording-list.
A file that crosses the day's edge belongs to both days; any other file of a neighbouring day to neither list.
"""
import argparse
from collections import Counter, defaultdict
from datetime import datetime, timedelta, timezone
from decimal import Decimal, localcontext
import fcntl
from fractions import Fraction
import hashlib
import json
import os
from pathlib import Path
import re
import runpy
import sys
import zlib

DAY_MS, WINDOW_MS, MINUTE_MS = 86_400_000, 900_000, 60_000
CENT = 1_000_000  # in the replay's unit, 10^-8 US dollars
EXTRA_CENT = 1  # taken off every contract, on top of the fee
BLOCK = 1 << 20  # sealed files are filled up to this size, so that their size says nothing
MARK = "score-round"
EPOCH = datetime(1970, 1, 1, tzinfo=timezone.utc)
REPLAY_AGAIN, LEFT_OUT, STOP = 3, 4, 5
DISCLAIMER = ("Replay of recorded paper data. A pass means worth a paper trial. "
              "It is not evidence of live fills or profitability.")
NUMBER = (int, Fraction)
SETTINGS = {"round": str, "rounds_file": str, "folder": str, "replay_settings": str, "ideas": dict, "first_day": str,
            "tuning": {"good_days": int, "windows_per_trade": NUMBER, "finalists": int}, "looks": list,
            "pass_windows": int, "hand_check_over_cents": NUMBER, "covered_percent": NUMBER, "result_mark": str,
            "stop": {"failed_days_of_one_idea": int, "days_left_out": int}}


class Refused(Exception):
    """Nothing was scored. The text names the cause and never a result."""

    def __init__(self, text, code=1):
        super().__init__(text)
        self.code = code


def parse_time(text):
    try:
        at = datetime.fromisoformat(text.replace("Z", "+00:00"))
        return (at - EPOCH) // timedelta(milliseconds=1)
    except (ValueError, TypeError):
        raise Refused(f"not a time with a time zone, such as 2030-01-01T00:00:00Z: {text}") from None


def stamp(ms):
    return (EPOCH + timedelta(milliseconds=ms)).strftime("%Y-%m-%dT%H:%M:%SZ")


def digest(path, size=None):
    """The checksum of a file, or of its first `size` bytes."""
    try:
        with open(path, "rb") as file:
            if size is not None:
                return hashlib.sha256(file.read(size)).hexdigest()
            return hashlib.file_digest(file, "sha256").hexdigest()
    except OSError as error:
        raise Refused(f"cannot read {path}: {error.strerror}") from None


def listed(path, form, what):
    """The fields of each line of a plain list."""
    try:
        lines = path.read_text(encoding="utf-8").splitlines()
    except (OSError, ValueError):
        raise Refused(f"cannot read the list {path}") from None
    rows = []
    for number, line in enumerate(lines, 1):
        if line.strip() and not line.lstrip().startswith("#"):
            found = re.fullmatch(form, line.strip())
            if not found:
                raise Refused(f"{path}, line {number}, is not {what}")
            rows.append(found.groups())
    return rows


def read_result(path, day, files, mark):
    """The checksum of a day check's result and its series, if it says that this day and recording are good."""
    try:
        data = path.read_bytes()
        said = json.loads(data)
        if not isinstance(said, dict):
            raise ValueError
    except (OSError, ValueError, RecursionError):
        raise Refused(f"{path} is no result of a day check") from None
    try:
        recorded = {(file["name"], file["bytes"], file["sha256"]) for file in said["recorded"]}
        sound = (said.keys() == {"format", "day", "verdict", "final", "series", "recorded", "neighbours", "reading",
                                 "day_check_sha256"} and said["format"] == "day_result_1"
                 and len({name for name, *_ in recorded}) == len(said["recorded"])
                 and all(coin.keys() == {"verdict", "covered", "markets"}
                         and all(market.keys() == {"market", "opens", "lost"} and type(market["lost"]) is bool
                                 for market in coin["markets"])
                         and len({market["market"] for market in coin["markets"]}) == len(coin["markets"])
                         for coin in said["series"].values()))
    except (KeyError, TypeError, AttributeError):
        sound = False
    if not sound:
        raise Refused(f"{path} is not in the form that --help shows")
    if said["day"] != day:
        raise Refused(f"{path} is of another day than {day}")
    if not isinstance(said["reading"], str) or said["reading"].partition(";")[2].strip() != mark:
        raise Refused(f"{path} does not carry the mark of the settings: its reading must end with '; {mark}'")
    if said["verdict"] != "good" or any(coin["verdict"] != "good" for coin in said["series"].values()):
        raise Refused(f"{path} does not say that the day is good")
    if said["final"] is not True:
        raise Refused(f"{path} is provisional: finish the day check first")
    if recorded != {(name, int(size), sha) for sha, size, name in files}:
        raise Refused(f"{path} is of another recording than the recording list")
    return hashlib.sha256(data).hexdigest(), said["series"]


def write_whole(path, data):
    """Write a private file, whole or not at all."""
    draft = path.with_name(path.name + ".partial")
    draft.unlink(missing_ok=True)
    with open(os.open(draft, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "wb") as file:
        file.write(data)
        file.flush()
        os.fsync(file.fileno())
    draft.replace(path)
    folder = os.open(path.parent, os.O_RDONLY)
    try:
        os.fsync(folder)
    finally:
        os.close(folder)


# The score

def at_least(net, squared_error, mark):
    """Whether net / standard error >= mark, without rounding."""
    square = mark * mark * squared_error
    return (net >= 0 and net * net >= square) if mark >= 0 else (net >= 0 or net * net <= square)


def score(trades):
    """The figures of some trades. Trades of one opening time make one result."""
    windows = defaultdict(list)
    for trade in trades:
        windows[trade["open"]].append(trade)
    results = []
    for group in windows.values():
        cents = sum(trade["contracts"] * (100 * trade["won"] - EXTRA_CENT) - Fraction(trade["cost"] + trade["fee"], CENT)
                    for trade in group)
        results.append(cents / sum(trade["contracts"] for trade in group))
    n = len(results)
    net = Fraction(sum(results)) / n if n else None
    return {"n": n, "net": net,
            "squared_error": sum((result - net) ** 2 for result in results) / (n - 1) / n if n > 1 else None,
            "without_best": Fraction(sum(results) - max(results)) / (n - 1) if n > 1 else None}


def rounded(value, places=2):
    return "none" if value is None else f"{Decimal(value.numerator) / value.denominator:.{places}f}"


def root(value):
    with localcontext(prec=40):
        return None if value is None else Fraction((Decimal(value.numerator) / value.denominator).sqrt())


def ratio(figures):
    """Net / standard error, for printing and ranking. None without a spread."""
    return figures["net"] / root(figures["squared_error"]) if figures["squared_error"] else None


def tuning_passes(figures, windows, rules):
    return bool(figures["n"] * rules["windows_per_trade"] >= windows and figures["squared_error"]
                and figures["net"] > 0 and figures["without_best"] > 0)


def look_verdict(figures, look, pass_windows):
    spread = figures["squared_error"]
    if (spread and at_least(figures["net"], spread, look["pass"]) and figures["n"] >= pass_windows
            and figures["without_best"] > 0):
        return "pass"
    if "drop" not in look:
        return "not passed"
    return "drop" if spread and not at_least(figures["net"], spread, look["drop"]) else "carry on"


# The round

def read_settings(path):
    def shaped(value, shape, name):
        if isinstance(shape, dict):
            if not isinstance(value, dict) or value.keys() != shape.keys():
                raise Refused(f"settings: {name} needs exactly {', '.join(shape)}")
            for key in shape:
                shaped(value[key], shape[key], key)
        elif not isinstance(value, shape) or isinstance(value, bool) or value in ("", [], {}):
            raise Refused(f"settings: {name} has a wrong value")
        elif shape in (int, NUMBER) and value <= 0:
            raise Refused(f"settings: {name} must be above 0")

    def once(pairs):
        names = Counter(name for name, _ in pairs)
        for name in names:
            if names[name] > 1:
                raise Refused(f"settings: {name} is there twice")
        return dict(pairs)

    try:
        settings = json.loads(path.read_bytes(), parse_float=Fraction, object_pairs_hook=once)
    except (OSError, ValueError):
        raise Refused(f"the settings file {path} is not readable JSON") from None
    shaped(settings, SETTINGS, "the file")
    if re.search(r"\s", settings["round"]):
        raise Refused("settings: round must be one word")
    if settings["covered_percent"] > 100:
        raise Refused("settings: covered_percent cannot be above 100")
    if settings["result_mark"] != settings["result_mark"].strip():
        raise Refused("settings: result_mark has a wrong value: no space before or after it")
    days = settings["tuning"]["good_days"]
    for look in settings["looks"]:
        last = look is settings["looks"][-1]
        shape = {"good_days": int, "pass": NUMBER, **({} if last else {"drop": NUMBER})}
        if (not isinstance(look, dict) or look.keys() != shape.keys()
                or any(not isinstance(look[key], shape[key]) or isinstance(look[key], bool) for key in shape)
                or look["good_days"] <= days or look["pass"] <= 0 or look.get("drop", -1) >= look["pass"]):
            raise Refused("settings: each look needs more good_days than the one before, a pass mark above 0 and, "
                          "except the last, a lower drop mark")
        days = look["good_days"]
    for idea, files in settings["ideas"].items():
        if not isinstance(files, dict) or not files or not all(isinstance(file, str) for file in files.values()):
            raise Refused(f"settings: idea {idea} needs one strategy file for each series")
        for file in files.values():
            if any(word in Path(file).name.lower() for word in ("settings", "scenario")):
                raise Refused(f"`metten replay` leaves out {file} because of its name")
    return settings


class Round:
    """The settings, and, once loaded, what the rounds file says has happened. Keeps that file locked."""

    def __init__(self, path):
        self.path = path
        self.settings = read_settings(path)
        self.name = self.settings["round"]
        self.folder = self.at(self.settings["folder"])
        if not self.folder.is_dir():
            raise Refused(f"the folder {self.folder} does not exist")
        self.first_day = parse_time(self.settings["first_day"])
        if self.first_day % WINDOW_MS:
            raise Refused("settings: first_day must be on a quarter hour")
        rounds = self.at(self.settings["rounds_file"])
        try:
            self.file = open(rounds, "r+", encoding="utf-8")
        except OSError as error:
            raise Refused(f"cannot open the rounds file {rounds}: {error.strerror}") from None

    def load(self):
        fcntl.flock(self.file, fcntl.LOCK_EX)
        text = self.file.read()
        self.needs_newline = bool(text) and not text.endswith("\n")
        self.frozen = self.tuning = None
        self.damaged = defaultdict(list)  # day -> the files found damaged before it was noted
        self.programs, self.days, self.recordings, self.sealed, self.looks = {}, {}, {}, {}, {}
        self.failures, self.failures_since_resume, self.looked_elsewhere = [], [], []
        self.failed_since_check = {}  # each such day's latest failure
        for number, line in enumerate(text.split("\n"), 1):
            if re.match(rf"\S*\s+{MARK}\s", line):
                try:
                    _, mark, name, kind, said = line.split("\t")
                    said = json.loads(said)
                    if mark != MARK:
                        raise ValueError
                    if name == self.name:
                        self.take(kind, said)
                    elif kind == "look":
                        self.looked_elsewhere += [parse_time(day) for day in said["days"]]
                except (ValueError, KeyError, TypeError, AttributeError):
                    raise Refused(f"line {number} of the rounds file cannot be read") from None

    def at(self, name):
        return self.path.parent / name

    def take(self, kind, said):
        def once(known, key):
            if key in known:
                raise Refused(f"the rounds file has two lines '{kind}' for {key}")
            known[key] = said

        if kind == "freeze":
            if self.frozen:
                raise Refused("the rounds file has two lines 'freeze'")
            self.frozen = said
        elif kind == "day":
            once(self.days, said["day"])
        elif kind == "recording":
            self.recordings[said["day"]] = said
            self.damaged[said["day"]] += [file for file in said.get("damaged", []) if file not in self.damaged[said["day"]]]
            self.failed_since_check.pop(said["day"], None)
        elif kind == "sealed":
            once(self.sealed, said["day"])
        elif kind == "failed":
            self.failures.append(said)
            self.failures_since_resume.append(said)
            self.failed_since_check[said["day"]] = said
        elif kind == "resume":
            self.failures_since_resume = []
        elif kind == "tuning":
            if self.tuning:
                raise Refused("the rounds file has two lines 'tuning'")
            self.tuning = said
        elif kind == "look":
            once(self.looks, said["good_days"])
        elif kind != "program":
            raise ValueError
        if kind in ("freeze", "program"):
            self.programs[said["program"]["sha256"]] = said["program"]

    def note(self, kind, said):
        """Add one line to the rounds file, safe on disk before anything is printed."""
        self.file.seek(0, os.SEEK_END)
        now = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
        self.file.write("\n" * self.needs_newline + "\t".join([now, MARK, self.name, kind, json.dumps(said)]) + "\n")
        self.file.flush()
        os.fsync(self.file.fileno())
        self.needs_newline = False
        self.take(kind, said)

    def files_now(self):
        """The checksum of every file of the round, as it is on disk."""
        return {"settings": digest(self.path), "replay_settings": digest(self.at(self.settings["replay_settings"])),
                "ideas": {idea: {series: digest(self.at(file)) for series, file in files.items()}
                          for idea, files in self.settings["ideas"].items()}}

    def ready(self):
        """Refuse unless the round is frozen, unchanged and not stopped."""
        if not self.frozen:
            raise Refused("the program, files and settings are not in the rounds file yet: use freeze first")
        now = self.files_now()
        changed = [name for name in ("settings", "replay_settings") if now[name] != self.frozen[name]]
        changed += [f"{idea} {series}" for idea, files in now["ideas"].items() for series, sha in files.items()
                    if sha != self.frozen["ideas"].get(idea, {}).get(series)]
        if changed:
            raise Refused(f"changed since the round was frozen: {', '.join(changed)}")
        why = self.why_stopped()
        if why:
            raise Refused(f"the round is stopped: {why}. Ask the person in charge", STOP)

    def left_out(self, failures=None):
        count = Counter(failure["day"] for failure in (self.failures if failures is None else failures))
        return [day for day in count if sum(failure["day"] == day for failure in self.failures) >= 2]

    def why_stopped(self):
        limits, recent = self.settings["stop"], self.failures_since_resume
        ideas = Counter(idea for idea, _ in {(idea, failure["day"]) for failure in recent for idea in failure["ideas"]})
        often = sorted(idea for idea, days in ideas.items() if days >= limits["failed_days_of_one_idea"])
        if often:
            return f"idea {', '.join(often)} failed on {limits['failed_days_of_one_idea']} days"
        if len(self.left_out(recent)) >= limits["days_left_out"]:
            return f"{limits['days_left_out']} days are left out"
        return None

    def program(self, binary):
        sha = digest(binary)
        if sha not in self.programs:
            raise Refused(f"{binary} is not the round's program")
        return self.programs[sha]

    def good_days(self, count):
        """The first `count` good days, oldest first. No day before the last of them may be unjudged."""
        found, at, left_out = [], self.first_day, self.left_out()
        while len(found) < count:
            day = stamp(at)
            if day not in self.days and day not in left_out:
                raise Refused(f"only {len(found)} of {count} good days so far: {day} was not checked")
            if day not in left_out and "bad" not in self.days[day]:
                found.append(day)
            at += DAY_MS
        return found

    def check_day(self, day):
        at = parse_time(day)
        if at < self.first_day or (at - self.first_day) % DAY_MS:
            raise Refused(f"{day} is not the start of a day of this round")
        return stamp(at)

    def day_to_replay(self, day, damaged=False):
        """The day, if it still waits for its replay. `damaged`: or if a damaged file kept it from being noted."""
        day = self.check_day(day)
        if day in self.left_out():
            raise Refused(f"{day} is left out, and stays out")
        if day not in self.days and not (damaged and day in self.recordings):
            raise Refused(f"{day} was not checked before its replay")
        if "bad" in self.days.get(day, {}):
            raise Refused(f"{day} is a bad day")
        if day in self.sealed:
            raise Refused(f"{day} is already sealed. Delete the new replay unread")
        return day

    def passed(self, day):
        return day in self.recordings and not self.recordings[day]["faults"]

    def seen_elsewhere(self, day):
        begin = parse_time(day)
        return any(begin < other + DAY_MS and other < begin + DAY_MS for other in self.looked_elsewhere)

    def recording_passed(self, day):
        """Refuse a day whose recording did not pass its latest check before the seal."""
        faults = self.recordings.get(day, {"faults": ["no check was finished"]})["faults"]
        if faults:
            raise Refused(f"{day}: its recording has not passed its check: {'; '.join(faults)}")

    def day_lists(self, day):
        path = self.folder / f"{day.replace(':', '')}.day"
        if digest(path) != self.days[day]["sha256"]:
            raise Refused(f"the lists of {day} were changed")
        return json.loads(path.read_bytes())

    def wanted(self, day):
        """The ideas a day's replay must hold, and those it may hold."""
        earlier = [stamp(at) for at in range(self.first_day, parse_time(day), DAY_MS)]
        left_out = self.left_out()
        for before in earlier:
            if before not in self.days and before not in left_out:
                raise Refused(f"{before} comes before {day} and was not checked")
        good = [before for before in earlier if before not in left_out and "bad" not in self.days[before]]
        if len(good) < self.settings["tuning"]["good_days"]:
            return set(self.settings["ideas"]), set(self.settings["ideas"])
        if not self.tuning:
            raise Refused(f"{day} is a holdout day, and the finalists are not in the rounds file yet")
        finalists = set(self.tuning["finalists"])
        settled = {idea for look in self.looks.values() for idea, said in look["ideas"].items()
                   if said["verdict"] != "carry on"}
        if finalists <= settled:
            raise Refused("no idea is left in this round")
        return finalists - settled, finalists

    def fail(self, day, reason, ideas, replays, guilty=(), again="Check the recording again and replay the day once more"):
        """Count a failed replay of a day once, and say what comes next. `guilty` are the replays with the fault."""
        if guilty and set(guilty) <= {sha for failure in self.failures for sha in failure["replays"]}:
            raise Refused(f"{day}: this same replay was already counted as failed")
        # Without a replay's file, only a new check shows that this is another failure.
        before = self.failed_since_check.get(day)
        if before and not (guilty and before["replays"]):
            raise Refused(f"{day}: this failure was already counted. Only after a new check can another one count")
        self.note("failed", {"day": day, "reason": reason, "ideas": sorted(ideas), "replays": replays})
        out = day in self.left_out()
        text = f"{day}: {reason}. " + ("It failed twice: the day is left out for every idea" if out else again)
        stopped = self.why_stopped()
        if stopped:
            raise Refused(f"{text}. STOP, {stopped}: ask the person in charge", STOP)
        raise Refused(text, LEFT_OUT if out else REPLAY_AGAIN)


# A replay's file

def read_replay(path):
    if path.name.endswith(".partial"):
        raise Refused(f"{path} is left over from a replay that was killed. Delete it unread")
    try:
        data = path.read_bytes()
        report = json.loads(data)
        report = {"sha256": hashlib.sha256(data).hexdigest(), "path": path,
                  "complete": report["all_strategies_replayed"], "used": report["recording_files"],
                  "incomplete": report["recording"]["incomplete_files"],
                  "damaged": report["recording"]["skipped_corrupt_lines"],
                  "strategies": report["strategies"], "markets": report["markets"]}
        [(file["name"], file["bytes"]) for file in report["used"]]
        [(said["strategy_file"], said["error"], said["markets_seen"], said["filled_contracts"], said["control_state"])
         for said in report["strategies"]]
        return report
    except OSError as error:
        raise Refused(f"cannot read the replay {path}: {error.strerror}") from None
    except (ValueError, KeyError, TypeError, AttributeError, RecursionError):
        raise Refused(f"{path} is not a whole file of `metten replay --markets-file`") from None


def read_replays(paths):
    if len({path.resolve() for path in paths}) != len(paths):
        raise Refused("the same replay is given twice")
    return [read_replay(path) for path in paths]


def strategy_of(reports, files):
    """Which idea and series each reported strategy file is, by its checksum. None for a strange one."""
    known = {sha: (idea, series) for idea, by_series in files.items() for series, sha in by_series.items()}
    return {file: known.get(digest(file)) for file in
            {said["strategy_file"] for report in reports for said in report["strategies"]}}


def faults_of(reports, recorded, which, must, may, files):
    """Everything that costs the day, in words, the ideas that failed and the checksums of the replays at fault."""
    faults, ideas, guilty = [], set(), set()
    for report in reports:
        known = len(faults)
        used = Counter((file["name"], file["bytes"]) for file in report["used"])
        names, expected = {name for name, _ in used}, dict(recorded)
        for name in sorted(expected.keys() - names):
            faults.append(f"recorded file {name} is missing from the replay")
        for name in sorted(names - expected.keys()):
            faults.append(f"recorded file {name} is not in the day's list")
        for (name, size), count in sorted(used.items()):
            if name in expected and (size != expected[name] or count > 1):
                faults.append(f"recorded file {name} has another size than in the day's list" if count == 1 else
                              f"recorded file {name} was read twice")
        if report["incomplete"] != []:
            faults.append(f"damaged recording file {', '.join(map(str, report['incomplete']))}")
        if report["damaged"] != 0:
            faults.append("damaged lines in the recording")
        failed = [said["strategy_file"] for said in report["strategies"] if said["error"] is not None]
        for file in failed:
            faults.append(f"strategy file {Path(file).name} ended with a replay error")
            ideas |= {which[file][0]} if which[file] else set()
        if report["complete"] is not True and not failed:
            faults.append("the replay says that not every strategy was replayed")
        if len(faults) > known:
            guilty.add(report["sha256"])
    alone = len(faults)
    found = Counter(said["strategy_file"] for report in reports for said in report["strategies"])
    seen = Counter(which[file] for file in found.elements() if which[file])
    for file in sorted(found):
        if not which[file] or which[file][0] not in may:
            faults.append(f"strategy file {Path(file).name} is extra or not the frozen one")
    for idea in sorted(may):
        for series in files[idea]:
            if seen[idea, series] > 1:
                faults.append(f"strategy file of {idea} {series} is there twice")
            elif idea in must and not seen[idea, series]:
                faults.append(f"strategy file of {idea} {series} is missing from the results")
                ideas.add(idea)
    if len(faults) > alone and not guilty:  # a fault of the set, which no single part shows
        guilty = {report["sha256"] for report in reports}
    return list(dict.fromkeys(faults)), ideas, guilty


def trades_of(reports, which, ideas, day, markets):
    """Every purchase of a day by idea and series. What opens on another day is dropped unread."""
    begin, trades, seen = parse_time(day), defaultdict(list), set()
    for report in reports:
        rows, contracts = Counter(), Counter()
        for row in report["markets"]:
            try:
                file, ticker, opened, side = (row[key] for key in ("strategy_file", "ticker", "open_utc_ms", "side"))
                bought, sold, cost, fee = (row[key] for key in (
                    "contracts_bought", "contracts_sold", "cost_usd_1e8", "fee_usd_1e8"))
                winner, realized = row["winning_side"], row["realized_net_usd_1e8"]
                idea, series = which[file]
                sound = (all(type(number) is int and number >= 0 for number in (opened, bought, sold, cost, fee))
                         and winner in ("yes", "no", "unknown") and (side in ("yes", "no") if bought else side is None)
                         and ticker.split("-")[0] == series and (file, ticker) not in seen
                         and (sold or winner == "unknown" or not bought
                              or realized == 100 * CENT * bought * (side == winner) - cost - fee))
            except (KeyError, TypeError, AttributeError, ValueError):
                sound = False
            if not sound:
                raise Refused(f"{report['path']} has a row that cannot be right")
            if sold:
                raise Refused("a contract was sold early: this round's score does not know such trades. Scoring stops")
            seen.add((file, ticker))
            rows[file] += 1
            contracts[file] += bought
            if idea not in ideas or not begin <= opened < begin + DAY_MS:
                continue
            if ticker not in markets or markets[ticker]["open"] != opened:
                raise Refused(f"{day}: a replayed market is not in the day's list of markets, or opened at another time")
            if bought:
                saved = markets[ticker]["winner"]
                if "unknown" not in (winner, saved) and winner != saved:
                    raise Refused(f"{day}: the recording and the saved results name different winners for a market. "
                                  "Ask the person in charge")
                trades[f"{idea} {series}"].append([ticker, opened, side, bought, cost, fee, winner])
        for said in report["strategies"]:
            if (rows[said["strategy_file"]], contracts[said["strategy_file"]]) != (
                    said["markets_seen"], said["filled_contracts"]):
                raise Refused(f"{report['path']}: the rows do not add up to the replay's own totals")
    return {name: sorted(found) for name, found in trades.items()}


# The commands

def freeze(round_, args):
    if not re.fullmatch(r"[0-9a-f]{40}", args.commit):
        raise Refused("--commit needs the full commit, 40 characters")
    now = round_.files_now()
    shas = [sha for files in now["ideas"].values() for sha in files.values()]
    if len(set(shas)) != len(shas):
        raise Refused("two strategy files are the same")
    said = now | {"program": {"commit": args.commit, "sha256": digest(args.metten)}}
    if round_.frozen and round_.frozen != said:
        raise Refused("the round is frozen with another program, file or settings")
    if not round_.frozen:
        round_.note("freeze", said)
    print("done")


def read_lists(round_, args, day):
    """A day's lists, read from its files for the first time or again, as they are stored, and the day's note."""
    begin = parse_time(day)
    series = {name for files in round_.settings["ideas"].values() for name in files}
    markets, opens = {}, set()
    for ticker, opened, winner in listed(args.markets, r"(\S+)\s+(\S+)\s+(yes|no|unknown)", "TICKER OPENING_TIME yes|no|unknown"):
        at = parse_time(opened)
        name = ticker.split("-")[0]
        if name not in series or ticker in markets or (name, at) in opens or at % WINDOW_MS or not begin <= at < begin + DAY_MS:
            raise Refused(f"{args.markets}: {ticker} is there twice, or is no market of this round and day")
        opens.add((name, at))
        markets[ticker] = {"open": at, "winner": winner, "lost": False}
    for name in sorted(series - {name for name, _ in opens}):
        raise Refused(f"{args.markets} lists no market of {name}")
    files = listed(args.recording_list, r"([0-9a-f]{64})\s+(\d+)\s+(\S+)", "SHA256 BYTES NAME")
    recorded = {name: int(size) for _, size, name in files}
    if not files or len(recorded) != len(files):
        raise Refused(f"{args.recording_list} is empty or names a file twice")
    result_sha, judged = read_result(args.result, day, files, round_.settings["result_mark"])
    for name in sorted(series):
        if name not in judged:
            raise Refused(f"{args.result} does not say that the day is good for {name}")
        coin = judged[name]
        listed_here = {(ticker, market["open"]) for ticker, market in markets.items() if ticker.split("-")[0] == name}
        listed_there = {(market["market"], parse_time(market["opens"])) for market in coin["markets"]}
        for only, where in ((listed_there - listed_here, args.result), (listed_here - listed_there, args.markets)):
            if only:
                raise Refused(f"{name}: only {where} lists a market at {', '.join(stamp(at) for at in sorted(at for _, at in only))}")
        lost = [market["market"] for market in coin["markets"] if market["lost"]]
        if type(coin["covered"]) is not int or coin["covered"] + len(lost) != len(coin["markets"]):
            raise Refused(f"{args.result}: the covered and lost quarter hours of {name} do not add up to the listed ones")
        for ticker in lost:
            markets[ticker]["lost"] = True
    data = json.dumps({"day": day, "markets": markets, "recorded": recorded,
                       "checksums": {name: sha for sha, _, name in files}}, sort_keys=True).encode()
    said = {"day": day, "end": stamp(begin + DAY_MS), "sha256": hashlib.sha256(data).hexdigest(),
            "result_sha256": result_sha, "recording_sha256": digest(args.recording_list),
            "markets_sha256": digest(args.markets)}
    return data, said


def files_of(lists):
    return [[lists["checksums"][name], size, name] for name, size in lists["recorded"].items()]


def not_kept(folder, files, damaged, unreadable):
    """Which files found damaged are not in the list and the folder as they must be. A file that was only cut off may be
    finished: it is the beginning of the finished file. Any other stays as it was listed."""
    listed, found = {name: (sha, int(size)) for sha, size, name in files}, {}
    for sha, size, name, kind in damaged:
        path = folder / name
        if name not in listed:
            found[name] = "it is not in the recording list"
        elif kind != "cut" and listed[name] != (sha, size):
            found[name] = "the list gives it another size or checksum"
        elif name in unreadable:
            continue  # as it is listed, as far as can be seen, and written down as damage again
        elif not path.is_file() or digest(path) != listed[name][0]:
            found[name] = "it is not in the folder as it is listed"
        elif kind == "cut" and digest(path, size) != sha:
            found[name] = "the listed file does not begin with the bytes of the one that was cut off"
    return [f"{name} was found damaged, and now {why}" for name, why in found.items()]


def check(round_, args):
    round_.ready()
    day = round_.check_day(args.day)
    begin, known = parse_time(day), round_.days.get(day)
    # A day that was looked at elsewhere never becomes good here. One that had passed before is left as it is.
    seen = round_.seen_elsewhere(day)
    if seen and not args.bad and (not known or round_.passed(day) and day not in round_.failed_since_check):
        raise Refused(f"{day} was already looked at in another round" + ("" if known else ". Note it with --bad"))
    lists = (args.markets, args.result, args.recording_list)
    if args.bad:
        if any(lists) or args.recording:
            raise Refused("a bad day needs no lists")
        if known and "bad" not in known:
            raise Refused(f"{day} is noted as a good day, and that is never changed")
        if not known:
            round_.note("day", {"day": day, "bad": args.bad})
        print(f"{day}: bad day, left out whole")
        return
    if not args.recording or not all(lists) and (any(lists) or not known):
        raise Refused("a good day needs --markets, --result, --recording-list and --recording. After its first check, "
                      "--recording alone will do")
    if known and "bad" in known:
        raise Refused(f"{day} is noted as bad, and that is never changed")
    data = None
    if all(lists):
        if known:
            changed = [str(path) for path, name in zip(lists, ("markets_sha256", "result_sha256", "recording_sha256"))
                       if digest(path) != known[name]]
            if changed:
                raise Refused(f"{day} was checked with other lists, and that is never changed. Changed since its first "
                              f"check: {', '.join(changed)}. Put the same file back, byte for byte, or repeat the check "
                              "with --recording alone: it goes on with what the first check stored")
        data, said = read_lists(round_, args, day)
        if known and known != said:
            raise Refused(f"{day} was checked with other lists, and that is never changed")
    stored = json.loads(data) if data else round_.day_lists(day)
    markets, files = stored["markets"], files_of(stored)
    faults, strange, broken, holes, hours = check_recording(args.recording, files, begin, markets,
                                                            round_.settings["covered_percent"])
    unreadable = {name for *_, name, kind in broken if kind == "unreadable"}
    lacking = [] if known else not_kept(args.recording, files, round_.damaged[day], unreadable)
    if lacking:
        raise Refused(f"{day}: {'; '.join(lacking)}. Nothing is noted. A damaged file is never left out, repaired or "
                      "replaced, not even by a copy that is whole; only one that was cut off may be given finished. Put the "
                      "file back as it was listed, with that list and result, repeat this check and use failed "
                      "--recording. If that cannot be done, use --bad")
    if strange and not known:
        raise Refused(f"{day}: this recording does not fit the day and its lists: {'; '.join(strange)}. Nothing is noted: "
                      "give the right lists and folder")
    checked = {"day": day, "faults": strange + faults, "hours": hours}
    if seen and not round_.passed(day):
        checked["faults"].append("the day was already looked at in another round")
    if broken and not known:
        # Only the fault is written down: the files, so that `failed` can count it, and the damaged ones, so that
        # they cannot be dropped, repaired or replaced afterwards.
        checked.update(files=files, damaged=broken)
    else:
        if data:
            write_whole(round_.folder / f"{day.replace(':', '')}.day", data)
        if not known:
            round_.note("day", said)
        for name in sorted({ticker.split("-")[0] for ticker in markets}):
            mine = [market for ticker, market in markets.items() if ticker.split("-")[0] == name]
            print(f"{day}: {name} {len(mine)} markets listed, {sum(market['lost'] for market in mine)} lost")
        for hole in holes:
            print(hole)
    # A sealed day keeps the check it was sealed with.
    if day not in round_.sealed and (round_.recordings.get(day) != checked or day in round_.failed_since_check):
        round_.note("recording", checked)
    if broken and not known:
        names = {kind: ", ".join(name for *_, name, its in broken if its == kind) for kind in ("cut", "damaged", "unreadable")}
        ways = {"cut": "If {} was not finished when it was copied, copy it again, make the list and the result from the "
                       "finished file and repeat this check. If the original has the fault too, use failed --recording",
                "damaged": "{} now stays as it is listed: no other copy is taken, not even a whole one. Use failed "
                           "--recording, or --bad",
                "unreadable": "{} now stays as it is listed: once that same file can be read, repeat this check. If it "
                              "never can, use failed --recording"}
        raise Refused(f"{day}: the recording is not as it should be: {'; '.join(checked['faults'])}. The day is not noted and "
                      f"its lists are not fixed. {'. '.join(ways[kind].format(names[kind]) for kind in ways if names[kind])}")
    if checked["faults"]:
        raise Refused(f"{day}: the recording is not as it should be: {'; '.join(checked['faults'])}. Nothing is counted, "
                      "and the day cannot be sealed: copy it again and repeat this check. If every copy has the fault, "
                      "use failed --recording")
    print("done")


def touched(opens, since, to):
    """The listed quarter hours that a hole touches. The time without a listed market is no part of the hole."""
    found, run = set(), []
    for at in range(since // WINDOW_MS * WINDOW_MS, to + WINDOW_MS, WINDOW_MS):
        if at in opens and at < to:
            run.append(at)
        elif run:
            if min(to, run[-1] + WINDOW_MS) - max(since, run[0]) > MINUTE_MS:
                found.update(run)
            run = []
    return found


def coverage(markets, holes, percent):
    """Which series have too few covered quarter hours, and what shows that the lists are of another recording."""
    few, unlisted, by_series = [], [], defaultdict(dict)
    for ticker, market in markets.items():
        by_series[ticker.split("-")[0]][market["open"]] = market["lost"]
    for name, opens in sorted(by_series.items()):
        missing = set().union(*(touched(opens, since, to) for since, to in holes))
        unknown = sorted(at for at in missing if not opens[at])
        if unknown:
            unlisted.append(f"{name}: not covered and not on the lost list: {', '.join(map(stamp, unknown))}")
        covered = len(opens) - len(missing)
        if covered * 100 < percent * len(opens):
            few.append(f"{name}: {covered} of {len(opens)} listed quarter hours are covered, fewer than covered_percent asks")
    return few, unlisted


def check_recording(folder, files, begin, markets, percent):
    """What is wrong with a day's recorded files, what shows that they or the lists are wrong, which files are
    damaged although they are the listed ones ("cut" off at the end only, "damaged" or "unreadable"), the holes and
    the hours."""
    tapes = runpy.run_path(str(Path(__file__).with_name("strategy-loop-eval.py")))
    scan, CUT = tapes["scan_tape"], tapes["CUT"]
    try:
        there = {path.name for path in folder.iterdir() if path.name.lower().endswith((".jsonl", ".jsonl.gz"))}
    except OSError as error:
        raise Refused(f"cannot read the recording {folder}: {error.strerror}") from None
    extra = [f"{name} is not in the day's list" for name in sorted(there - {name for *_, name in files})]
    close, read, faults, overlaps, strange, broken, holes, spans = begin + DAY_MS, 0, [], [], [], [], [], []
    end, before, recorded = None, "the day's start", 0
    for sha, size, name in sorted(files, key=lambda file: file[2]):
        path, known = folder / name, len(faults)
        if name not in there or not path.is_file():
            faults.append(f"{name} is missing")
            continue
        try:
            if path.stat().st_size != int(size):
                faults.append(f"{name} has another size than in the day's list")
            elif digest(path) != sha:
                faults.append(f"{name} has another checksum than in the day's list")
            listed_one = len(faults) == known
            first, last, _, damage = scan(path)
        except (OSError, Refused):
            if len(faults) == known:
                broken.append([sha, int(size), name, "unreadable"])
            faults.append(f"{name} cannot be read")
            continue
        if damage or first is None:
            if listed_one:
                # A file that was copied before anything was written to it is empty.
                broken.append([sha, int(size), name, "cut" if damage == CUT or int(size) == 0 else "damaged"])
            faults.append(f"{name} {damage or 'has no readable frames'}")
        if first is None:
            continue
        read += 1
        if last < begin or first >= close:
            strange.append(f"{name} lies outside the day")
        if end is not None and first + MINUTE_MS < end:
            overlaps.append(f"{name} starts before the end of {before}")
        covered = begin if end is None else max(begin, end)
        if first - covered > MINUTE_MS:
            spans.append((covered, min(first, close)))
            holes.append(f"Hole of {(first - covered) / MINUTE_MS:.1f} minutes between {before} and {name}")
        recorded += max(0, min(last, close) - max(first, begin))
        end, before = last if end is None else max(end, last), name
    covered = begin if end is None else max(begin, end)
    if close - covered > MINUTE_MS:
        spans.append((covered, close))
        holes.append(f"Hole of {(close - covered) / MINUTE_MS:.1f} minutes between {before} and the day's end")
    # A file that cannot be read may hold the day: that is damage, not a mix-up.
    if not recorded and not strange and read == len(files):
        strange.append("no recorded time inside the day")
    few = []
    # A hole that a bad copy leaves says nothing about the lists.
    if not faults and not strange:
        few, strange = coverage(markets, spans, percent)
    return extra + faults + overlaps + few, strange, broken, holes, f"{recorded / 3_600_000:.1f}"


def sealed_path(round_, day):
    return round_.folder / f"{day.replace(':', '')}.sealed"


def seal(round_, args):
    round_.ready()
    day = round_.day_to_replay(args.day)
    round_.recording_passed(day)
    program = round_.program(args.metten)
    must, may = round_.wanted(day)
    lists, files = round_.day_lists(day), round_.frozen["ideas"]
    reports = read_replays(args.replay)
    which = strategy_of(reports, files)
    faults, ideas, guilty = faults_of(reports, lists["recorded"], which, must, may, files)
    if faults:
        round_.fail(day, "; ".join(faults), ideas, sorted(report["sha256"] for report in reports), guilty,
                    "Delete this replay unread and replay the day once more")
    trades = trades_of(reports, which, must, day, lists["markets"])
    pack = {"round": round_.name, "day": day, "program": program, "incomplete_files": [], "damaged_lines": 0, "errors": 0,
            "replay_settings": round_.frozen["replay_settings"], "files": {idea: files[idea] for idea in sorted(must)},
            "trades": trades,
            # Told only with the score, because it hints at a result.
            "ended_early": sorted(which[said["strategy_file"]] for report in reports for said in report["strategies"]
                                  if said["control_state"] == "stopped")}
    # Packed, so that no search or listing shows a result by accident. This is a seal, not a lock.
    data = zlib.compress(json.dumps(pack).encode())
    data += bytes(-len(data) % BLOCK)
    write_whole(sealed_path(round_, day), data)
    round_.note("sealed", {"day": day, "sha256": hashlib.sha256(data).hexdigest(), "program": program})
    # They also hold what opened after this day.
    for report in reports:
        report["path"].unlink()
    print("done")


def failed(round_, args):
    round_.ready()
    day = round_.day_to_replay(args.day, damaged=bool(args.recording))
    round_.wanted(day)
    if args.recording:
        if round_.passed(day):
            raise Refused(f"{day}: its recording has passed its check")
        noted = day in round_.days
        lists = round_.day_lists(day) if noted else None
        faults, strange, broken, _, _ = check_recording(
            args.recording, files_of(lists) if noted else round_.recordings[day]["files"], parse_time(day),
            lists["markets"] if noted else {}, round_.settings["covered_percent"])
        if not noted and not broken:
            raise Refused(f"{day}: no file is still as its latest check found it, damaged. Nothing is counted: use check, "
                          "with lists of this recording")
        faults = strange + faults
        if noted and round_.seen_elsewhere(day):
            faults.append("the day was already looked at in another round")
        if not faults:
            raise Refused(f"{day}: nothing is wrong with this recording. Use check")
        round_.fail(day, "the recording does not pass its check: " + "; ".join(faults), [], [],
                    again="Copy the recording again, check it and replay the day once more")
    known = {sha: idea for idea, files in round_.frozen["ideas"].items() for sha in files.values()}
    ideas = {known.get(digest(path)) for path in args.strategy}
    if None in ideas:
        raise Refused("--strategy names a file that is not one of the round's")
    names = ", ".join(path.name for path in args.strategy)
    round_.fail(day, "the replay gave no file" + (f" for {names}" if names else ""), ideas, [])


def open_sealed(round_, day):
    """A sealed day, if nothing about it was changed."""
    if day not in round_.sealed:
        raise Refused(f"{day} is not replayed and sealed yet")
    round_.recording_passed(day)
    path = sealed_path(round_, day)
    if not path.is_file():
        raise Refused(f"the sealed file of {day} is missing")
    data = path.read_bytes()
    if hashlib.sha256(data).hexdigest() != round_.sealed[day]["sha256"]:
        raise Refused(f"the sealed file of {day} was changed")
    pack = json.loads(zlib.decompressobj().decompress(data))
    if (pack["round"], pack["day"]) != (round_.name, day):
        raise Refused(f"the sealed file of {day} is of another day or round")
    if round_.programs.get(pack["program"]["sha256"]) != pack["program"]:
        raise Refused(f"{day} was replayed with another program")
    if pack["replay_settings"] != round_.frozen["replay_settings"] or any(
            files != round_.frozen["ideas"].get(idea) for idea, files in pack["files"].items()):
        raise Refused(f"{day} was replayed with other files")
    if pack["incomplete_files"] or pack["damaged_lines"] or pack["errors"]:
        raise Refused(f"{day} has a damaged line or a replay error: no verdict")
    return pack


def compare(round_, args):
    round_.ready()
    if not re.fullmatch(r"[0-9a-f]{40}", args.commit):
        raise Refused("--commit needs the full commit, 40 characters")
    program = {"commit": args.commit, "sha256": digest(args.metten)}
    replays = {round_.check_day(day): [Path(name) for name in names] for day, *names in args.day}
    if len(replays) != len(args.day) or not all(replays.values()):
        raise Refused("each --day needs its replays, and is given once")
    missing = sorted(round_.sealed.keys() - replays.keys())
    if program["sha256"] not in round_.programs and missing:
        raise Refused(f"another program needs every day already replayed: {', '.join(missing)}")
    same = True
    for day, paths in replays.items():
        pack, lists, reports = open_sealed(round_, day), round_.day_lists(day), read_replays(paths)
        which, ideas = strategy_of(reports, round_.frozen["ideas"]), set(pack["files"])
        faults, _, _ = faults_of(reports, lists["recorded"], which, ideas, ideas, round_.frozen["ideas"])
        if faults:
            raise Refused(f"{day}: {'; '.join(faults)}")
        same = trades_of(reports, which, ideas, day, lists["markets"]) == pack["trades"] and same
    if same and program["sha256"] not in round_.programs:
        round_.note("program", {"program": program})
    print("same" if same else "different")
    return 0 if same else 1


def gather(round_, days, ideas):
    """Every idea's figures over some days, from the sealed files."""
    found = {idea: {"trades": [], "quarters": set(), "early": []} for idea in ideas}
    for day in days:
        pack, markets = open_sealed(round_, day), round_.day_lists(day)["markets"]
        for idea, said in found.items():
            if idea not in pack["files"]:
                raise Refused(f"{day} was sealed without {idea}")
            series = round_.settings["ideas"][idea]
            said["early"] += [f"{name} on {day}" for other, name in pack["ended_early"] if other == idea]
            said["quarters"] |= {market["open"] for ticker, market in markets.items()
                                 if ticker.split("-")[0] in series and not market["lost"]}
            for name in series:
                for ticker, opened, side, contracts, cost, fee, winner in pack["trades"].get(f"{idea} {name}", []):
                    winner = markets[ticker]["winner"] if winner == "unknown" else winner
                    said["trades"].append({"open": opened, "contracts": contracts, "cost": cost, "fee": fee,
                                           "won": winner == side, "unknown": winner == "unknown",
                                           "lost": markets[ticker]["lost"]})
    for said in found.values():
        said["counted"] = [trade for trade in said["trades"] if not trade["lost"]]
        said["figures"] = score(said["counted"])
    return found


def told(said, verdict):
    """One idea's printed figures, which the rounds file keeps too."""
    counted, figures, all_trades = said["counted"], said["figures"], score(said["trades"])
    contracts = sum(trade["contracts"] for trade in counted)
    early = {"RAN ONLY PART OF THE DAY, stopped early": ", ".join(said["early"])} if said["early"] else {}
    return {"verdict": verdict, **early, "windows with a trade": figures["n"],
            "1 trade per windows": rounded(Fraction(len(said["quarters"]), figures["n"]) if figures["n"] else None),
            "win rate %": rounded(Fraction(100 * sum(trade["won"] for trade in counted), len(counted)) if counted else None, 1),
            "average price, cents": rounded(
                Fraction(sum(trade["cost"] for trade in counted), contracts * CENT) if contracts else None),
            "net, cents": rounded(figures["net"]), "standard error": rounded(root(figures["squared_error"])),
            "ratio": rounded(ratio(figures), 4), "net without the best window": rounded(figures["without_best"]),
            "unknown results, counted as lost": sum(trade["unknown"] for trade in counted),
            "trades removed by the lost list": len(said["trades"]) - len(counted),
            "net with them (information only)": rounded(all_trades["net"]),
            "ratio with them (information only)": rounded(ratio(all_trades), 4),
            "replay errors": 0, "damaged lines": 0}


def hours_of(round_, days):
    return {day: round_.recordings[day]["hours"] for day in days}


def show(round_, title, days, record):
    print(f"# {title}\n\n{DISCLAIMER}\n\nDays: {len(days)}, {days[0]} to {stamp(parse_time(days[-1]) + DAY_MS)}")
    print(f"Recorded hours of 24: {', '.join(f'{day} {hours}' for day, hours in record['hours'].items())}")
    for day in (day for day in sorted(round_.left_out()) if day <= days[-1]):
        print(f"Left out: {day}: " + " / ".join(failure["reason"] for failure in round_.failures if failure["day"] == day))
    print(f"Days left out for a damaged line or replay error: {sum(day <= days[-1] for day in round_.left_out())}")
    print(f"Bad days: {sum('bad' in said and day <= days[-1] for day, said in round_.days.items())}")
    for idea, said in record["ideas"].items():
        print(f"\n## {idea}: {said['verdict']}\n")
        for name, value in said.items():
            if name != "verdict":
                print(f"- {name}: {value}")


def settle(round_, kind, known, record):
    """Keep a new verdict, or refuse one that differs from what was written down."""
    if known is None:
        round_.note(kind, record)
    elif known != record:
        raise Refused(f"the rounds file has another '{kind}' for these days: files, days or ideas were changed")


def tuning_record(round_):
    rules = round_.settings["tuning"]
    days = round_.good_days(rules["good_days"])
    found = gather(round_, days, round_.settings["ideas"])
    passed = [idea for idea, said in found.items() if tuning_passes(said["figures"], len(said["quarters"]), rules)]
    best = sorted(passed, key=lambda idea: -ratio(found[idea]["figures"]))[:rules["finalists"]]
    verdicts = {idea: "pass, goes on" if idea in best else "pass, but not among the best: out" if idea in passed
                else "no pass: out" for idea in found}
    return {"days": days, "sealed": {day: round_.sealed[day]["sha256"] for day in days},
            "hours": hours_of(round_, days), "holdout_from": stamp(parse_time(days[-1]) + DAY_MS),
            "finalists": {idea: round_.frozen["ideas"][idea] for idea in best},
            "ideas": {idea: told(said, verdicts[idea]) for idea, said in found.items()}}


def tuning(round_, args):
    round_.ready()
    record = tuning_record(round_)
    settle(round_, "tuning", round_.tuning, record)
    show(round_, "Tuning", record["days"], record)
    print(f"\nGo on to the holdout: {', '.join(record['finalists']) or 'none. The round ends'}")


def look(round_, args):
    round_.ready()
    planned = round_.settings["looks"]
    if args.good_days not in [plan["good_days"] for plan in planned]:
        raise Refused(f"no look is planned at {args.good_days} good days")
    if not round_.tuning:
        raise Refused("the finalists and dates are not in the rounds file: no look")
    strange = round_.looks.keys() - {plan["good_days"] for plan in planned}
    if strange:
        raise Refused("the rounds file has a look that was not planned")
    days = round_.good_days(args.good_days)
    for plan in planned:
        if plan["good_days"] < args.good_days and plan["good_days"] not in round_.looks:
            raise Refused(f"the look at {plan['good_days']} good days comes first")
    settle(round_, "tuning", round_.tuning, tuning_record(round_))
    alive = list(round_.tuning["finalists"])
    for plan in planned:
        if not alive:
            raise Refused("no idea is left in this round")
        holdout = days[len(round_.tuning["days"]):plan["good_days"]]
        ideas = {}
        for idea, said in gather(round_, holdout, alive).items():
            verdict = look_verdict(said["figures"], plan, round_.settings["pass_windows"])
            ideas[idea] = told(said, verdict)
            if verdict == "pass" and said["figures"]["net"] > round_.settings["hand_check_over_cents"]:
                ideas[idea]["before this pass counts"] = "check every trade by hand for a fault"
        record = {"good_days": plan["good_days"], "days": holdout,
                  "sealed": {day: round_.sealed[day]["sha256"] for day in holdout}, "hours": hours_of(round_, holdout),
                  "ideas": ideas}
        settle(round_, "look", round_.looks.get(plan["good_days"]), record)
        if plan["good_days"] == args.good_days:
            break
        alive = [idea for idea, said in ideas.items() if said["verdict"] == "carry on"]
    show(round_, f"Look at {args.good_days} good days", holdout, record)


def resume(round_, args):
    if not round_.why_stopped():
        raise Refused("the round is not stopped")
    round_.note("resume", {"decision": args.decision})
    print("done")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("settings", type=Path, help="the round's private settings file")
    commands = parser.add_subparsers(required=True, metavar="COMMAND")

    def command(run, *names):
        sub = commands.add_parser(run.__name__)
        sub.set_defaults(run=run)
        if "program" in names:
            sub.add_argument("--metten", type=Path, required=True, help="the program that ran the replay")
        if "commit" in names:
            sub.add_argument("--commit", required=True, help="the commit it was built from")
        if "day" in names:
            sub.add_argument("day", metavar="DAY")
        return sub

    command(freeze, "program", "commit")
    sub = command(check, "day")
    for name in ("--markets", "--result", "--recording-list"):
        sub.add_argument(name, type=Path)
    sub.add_argument("--recording", type=Path, help="the folder given to `metten replay`")
    sub.add_argument("--bad", metavar="REASON", help="note a day that was judged bad")
    command(seal, "program", "day").add_argument("replay", type=Path, nargs="+", help="the day's --markets-file files")
    sub = command(failed, "day").add_mutually_exclusive_group()
    sub.add_argument("--strategy", type=Path, nargs="+", default=[], help="whose replay failed")
    sub.add_argument("--recording", type=Path, help="the folder whose recording never passes its check")
    command(compare, "program", "commit").add_argument(
        "--day", nargs="+", action="append", default=[], metavar=("DAY", "REPLAY"))
    command(tuning)
    command(look).add_argument("good_days", type=int)
    command(resume).add_argument("decision", help="who decided what")
    args = parser.parse_args()
    try:
        round_ = Round(args.settings)
        with round_.file:
            round_.load()
            return args.run(round_, args)
    except Refused as refused:
        print(f"No score: {refused}", file=sys.stderr)
        return refused.code
    except Exception as error:  # its text could hold a result
        trace = error.__traceback__
        while trace.tb_next:
            trace = trace.tb_next
        print(f"No score: {type(error).__name__} in line {trace.tb_lineno} of {Path(trace.tb_frame.f_code.co_filename).name}",
              file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
