# Repository test checks

- **Rust workspace tests:** `cargo test --workspace --locked` exercises `crates/engine` (strategy grammar/evaluator, paper order lifecycle, partial fills, recovery, interruptions, daily risk, SQLite migrations) and `crates/runtime` (Kalshi/BRTI/Coinbase/Kraken adapters, mounted-file credentials, observed/controlled paper driver).
- **Controlled full-hour engine acceptance:** `cargo test -p metten-engine --release --locked --test strategy -- --ignored --nocapture`.
- **Script & example tests:**
  - `python3 tests/check-staged.test.py`
  - `python3 tests/paper-runner.test.py`
  - `python3 tests/strategy-loop-eval.test.py` (also runs `tests/score-round.test.py`)
  - `node --test tests/examples.test.mjs`
- **Built binary verification:** `python3 scripts/verify-paper.py target/release/metten`.
