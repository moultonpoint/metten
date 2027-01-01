# Verification scripts

- [`scripts/check-staged.py`](check-staged.py) — exports only staged Git changes to a disposable directory and runs a supplied check command (tested by `python3 tests/check-staged.test.py`).
- [`scripts/verify-paper.py`](verify-paper.py) — runs the built `metten` binary with `--paper-check` in a disposable owned workspace, enforces protocol/output/timeout bounds, and validates the resulting SQLite schema and paper accounting receipts (tested by `python3 tests/paper-runner.test.py`).
- [`scripts/strategy-loop-eval.py`](strategy-loop-eval.py) — ranks candidate strategy JSON on recorded tapes with a chronological holdout; see the [strategy loop playbook](../docs/agents/strategy-loop.md) (tested by `python3 tests/strategy-loop-eval.test.py`).
- [`scripts/score-round.py`](score-round.py) — scores a round of strategies by days, from `metten replay --markets-file` and a private settings file, and keeps the holdout sealed until a planned look; `--help` explains its commands and files (tested by `tests/score-round.test.py`, which `python3 tests/strategy-loop-eval.test.py` also runs).
- [`scripts/code-loop-gate.sh`](code-loop-gate.sh) — runs the full local gate for the [code loop](../docs/agents/code-loop.md) and prints one pass/fail line per check; `--no-docker` skips the container build.

Example:

```sh
cargo build --release --locked -p metten
python3 scripts/verify-paper.py target/release/metten
```
