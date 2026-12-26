# Strategy loop

An agent proposes strategy JSON, replays it on recorded tapes, and keeps only what also works on tapes it was not tuned on. The loop edits `metten_rules_2` JSON and nothing else: no Rust, settings, risk limits, credentials or harness thresholds. Replay and paper results never prove live fills or profitability.

Keep working files in `.scratch/strategy-loop/` (ignored by Git).

## 1. Collect tapes

`metten arena --record` writes rolling `frames-*.jsonl` tapes to `<workspace>/recordings`. The container records only when `METTEN_RECORD_TICKS=1` is set; the default is off. Tapes are pruned at 512 MiB or 14 days unless `METTEN_RECORD_MAX_MIB` or `METTEN_RECORD_MAX_AGE_DAYS` is raised.

Always evaluate a copy, because the recorder can prune a tape mid-run. From the checkout that started the container:

```sh
mkdir -p .scratch/strategy-loop
docker compose cp metten:/data/recordings .scratch/strategy-loop/tapes
```

Start only with at least three days of tapes, of which the holdout spans at least one full day. If there is less, report that and stop.

## 2. Change the JSON, within bounds

- Write each candidate as a new file in `.scratch/strategy-loop/candidates/`, following the [authoring recipe](../strategies/agent-authoring.md) and [field reference](../strategies/reference.md).
- Change one idea per candidate: a threshold, a time window, a confirmation count, or one condition. State the reason before replaying it.
- Do not add a data source or change the settings file without the owner's agreement.

## 3. Grade

```sh
cargo build --release --locked -p metten

# Every iteration: the holdout stays closed.
python3 scripts/strategy-loop-eval.py --tuning-only --out .scratch/strategy-loop/out \
  .scratch/strategy-loop/candidates examples/paper-settings.example.json .scratch/strategy-loop/tapes

# Once, at the end, with only the finalists left in the candidates directory: drop --tuning-only.
```

The harness orders tapes by recorded time and holds out the newest 30%. `KEEP` requires all of the following; anything else is `DISCARD` with its reasons:

- accepted by `metten validate`, and no replay error;
- positive settled net on both windows, after fees;
- at least 30 settled holdout trades;
- a real holdout, on tapes that do not look synthetic. Detection relies on market open times off the quarter hour, so it cannot catch every synthetic tape.

Ranking puts `KEEP` first, then sorts by tuning net. Do not re-rank by holdout net: choosing the best holdout result turns the holdout into a second tuning set.

Thirty trades is a floor against obvious noise, not statistical proof. The more finalists are graded, the likelier one passes by luck, so report how many candidates were tried.

## 4. Promote to the paper arena only

A `KEEP` earns a proposal to the owner to add that exact file to the paper arena, where it faces data that did not exist when it was written. Never promote directly to live. Live use needs separate owner authorization.

## Hard caps

- At most 5 iterations of 8 candidates for each set of tapes.
- Stop early after 2 iterations without a better tuning net.
- At most 3 finalists, and one holdout opening per set of tapes. After that, a new holdout must consist entirely of tapes recorded after the opening.
- Never lower `--min-trades` or move `--holdout-fraction` to rescue a candidate.
- "Nothing kept" is a valid result. Report it and stop.
