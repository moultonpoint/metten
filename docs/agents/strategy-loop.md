# Strategy loop

An agent proposes strategy JSON, replays it on recorded tapes, and keeps only what also works on tapes it was not tuned on. The loop edits `metten_rules_2` JSON and nothing else: no Rust, settings, risk limits, credentials or harness thresholds. Replay and paper results never prove live fills or profitability.

Keep each round in its own new folder under `.scratch/strategy-loop/` (ignored by Git). A round is one copied set of tapes, its candidates and its scoreboards. The commands below use `ROUND=.scratch/strategy-loop/<date>`.

## 1. Collect tapes

`metten arena --record` writes rolling `frames-*.jsonl.gz` tapes to `<workspace>/recordings`. The container records only when `METTEN_RECORD_TICKS=1` is set; the default is off. Tapes are compressed and hold every read: BTC and ETH together took 0.54 GB a day in one 45-minute sample, and busy hours take more. They are pruned at 512 MiB or 14 days unless `METTEN_RECORD_MAX_MIB` or `METTEN_RECORD_MAX_AGE_DAYS` is raised, so raise the size cap to keep more than about a day. Older uncompressed `.jsonl` tapes still replay.

Always evaluate a copy, because the recorder can prune a tape mid-run. From the checkout that started the container:

```sh
mkdir -p "$ROUND"
docker compose cp metten:/data/recordings "$ROUND/tapes"
```

Never copy into a folder that already has tapes: Docker would nest the new ones in a subfolder that the harness does not read.

Start only with at least four days of tapes, so that the newest 30% covers a full day. The first tuning run prints when the holdout starts without opening it. If it starts less than one day before the recording was copied, report that and stop.

## 2. Change the JSON, within bounds

- Write each candidate as a new file in `$ROUND/candidates/`, following the [authoring recipe](../strategies/agent-authoring.md) and [field reference](../strategies/reference.md).
- Change one idea per candidate: a threshold, a time window, a confirmation count, or one condition. State the reason before replaying it.
- Do not put "settings" or "scenario" in a file name; Metten skips such files, and the scoreboard flags them.
- Do not add a data source or change the settings file without the owner's agreement.

## 3. Grade

```sh
cargo build --release --locked -p metten

# Every iteration: the holdout stays closed. Use a new --out folder each time.
python3 scripts/strategy-loop-eval.py --out "$ROUND/out/1" \
  "$ROUND/candidates" examples/paper-settings.example.json "$ROUND/tapes"

# Once, at the end, with at most 3 finalists copied to their own folder.
python3 scripts/strategy-loop-eval.py --open-holdout --out "$ROUND/out/final" \
  "$ROUND/finalists" examples/paper-settings.example.json "$ROUND/tapes"
```

Run it in the background without a short time limit. Strategies that use rolling or change measurements, or `held_for`, replay far more slowly: a one-minute average took about 30 seconds per recorded hour. After a forced kill, check for a leftover `metten replay` process.

The harness orders tapes by recorded time and holds out the newest 30%. `KEEP` requires all of the following; anything else is `DISCARD` with its reasons:

- accepted by `metten validate`, and no replay error;
- positive net on both windows, after fees, counting a purchase with no recorded result as a total loss;
- at least 30 settled holdout trades;
- a real holdout, on tapes that do not look synthetic. Detection relies on market open times off the quarter hour, so it cannot catch every synthetic tape.

The scoreboard also names every damaged or cut-off tape, the longest hole between two tapes and the holdout's recorded hours. A cut at the end of the newest tape is normal. Read these lines before you trust a verdict: what follows the damage was not used.

Ranking puts `KEEP` first, then sorts by tuning net. Do not re-rank by holdout net: choosing the best holdout result turns the holdout into a second tuning set.

Thirty trades is a floor against obvious noise, not statistical proof. The more finalists are graded, the likelier one passes by luck, so report how many candidates were tried.

### Score a round by days

`scripts/score-round.py` is for a round planned by dates, with its own pass marks and several looks at the holdout. It scores each trade after the fee and one cent, and counts trades of the same opening time as one result. Its settings file holds the round's numbers and stays private, like its rounds file and its sealed folder. `python3 scripts/score-round.py --help` explains the files and exit codes; the order is:

1. `freeze`, once, before the first replay: the program, the strategy files and the settings.
2. For each day, `check` with its lists and the day check's result, or `check --bad REASON`. The day check is a program of your own that reads every recorded line and judges the day before any replay; `--help` shows the form of its result file. `check` takes only a final result that says good, for this day and for exactly the files of the recording list, and only if it carries the mark that the settings name as `result_mark`: with `"result_mark": "blue-heron"`, its `reading` must be `...; blue-heron`. It names every listed quarter hour of each series, and the list of markets must hold exactly those, so a missed one cannot be dropped from it. Its lost markets are the ones left out: no separate list is given. Without such a result the day is refused and nothing is noted. The day's lists and its result are fixed from its first `check`: keep these files unchanged, byte for byte. If one was changed, `check` names it; put it back, or repeat with `check DAY --recording FOLDER` alone, which goes on with what the first check stored. Nothing is fixed if the first `check` shows another day's recording, or a listed quarter hour that the recording misses and the result does not name as lost: give the right lists, result and folder. Nor is it if a file is cut off, damaged or unreadable although it is the listed one. List finished files only: one that is still being written when it is copied must be copied again, with a new list and result. Never drop, repair or replace a file with any other damage. From the first `check` that reports it until the day is noted, the file must stay in the list with the same name, size and checksum, and no other copy is taken, not even a whole one: count the fault with `failed DAY --recording FOLDER`, or note the day with `--bad`. So make the list from the original's checksums: if only the copy is damaged and the list was made from it, a good day is lost. A file that was only cut off at its end must stay in the list too, and the finished one must begin with the same bytes. A file that could not be read passes once it can be read and is the listed one. If each missed quarter hour is lost in the result, but a series keeps fewer of its listed ones than `covered_percent` in the settings, that is a fault of the recording. A missing file, or a copy that differs from the list, is one too, and what it leaves uncovered is judged only when the copy is whole. `check` sees holes between files and at the day's edges, not a silence inside a file, gaps of up to a minute however many they are, or a series that was not recorded; those are the day check's part. So the result may name more lost markets than the holes touch. The day can be sealed or scored only once its recording has passed. If it does not pass, copy the recording again, repeat `check`, and delete unread any replay made from the failed copy: `seal` cannot tell which copy a replay read. Then `metten replay --markets-file`, then `seal`. If `seal` ends with 3, delete the replay unread and replay the day once more.
   If every copy of the recording has the same fault, use `failed DAY --recording FOLDER`. This also works for a day that `check` did not note because of a damaged file. It checks the recording again and counts the fault like a failed replay: copy, check and replay once more the first time, and leave the day out the second time. After any `failed`, run `check` again before the next replay; without it a second failure is refused as the same one.
3. `tuning`, when the tuning days are sealed. It names the ideas that go on. Here and at a look, read each day's recorded hours and any line that says a run ended early: a run that hit a limit and stopped is scored with what it traded. A run that only pauses until the next day is not noticed, so use replay settings whose limits cannot be reached. Seal later days with only those.
4. `look N`, when N good days are sealed and a look is planned there.

Run `seal` from the folder in which the replay ran, or give the replay full paths: it finds the strategy files by the names in the replay, and knows them by their checksum. A seal keeps results from being shown by accident and shows a later change. It is not a lock: do not open a sealed file, a replay's file or its `.partial` before the look.

## 4. Promote to the paper arena only

A `KEEP` earns a proposal to the owner to add that exact file to the paper arena, where it faces data that did not exist when it was written. Never promote directly to live. Live use needs separate owner authorization.

## Hard caps

- At most 5 iterations of 8 candidates per round.
- Stop early after 2 iterations without a better tuning net.
- At most 3 finalists, and one holdout opening per round. The harness writes `holdout-opened.txt` beside the tapes and refuses a second opening; never delete that file.
- After an opening, a new round may use only tapes recorded after the newest tape in the opened one. Adding tapes to an existing round does not reset its caps.
- Never edit the harness, its thresholds or the settings file to rescue a candidate.
- "Nothing kept" is a valid result. Report it and stop.
