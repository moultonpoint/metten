# Agent code map

Use this map to find a change's entry point, boundaries, and existing tests.

## Workspace layout

| Concern | Source | Tests & docs |
| --- | --- | --- |
| Strategy JSON grammar, validation, explanation, evaluator | [crates/engine/src/strategy.rs](../../crates/engine/src/strategy.rs) | [crates/engine/tests/strategy.rs](../../crates/engine/tests/strategy.rs); [strategy reference](../strategies/reference.md) |
| Paper order lifecycle, partial fills, recovery, qualification | [crates/engine/src/paper.rs](../../crates/engine/src/paper.rs), [crates/engine/src/lib.rs](../../crates/engine/src/lib.rs) | `crates/engine/tests/{paper,observed,interruptions,recovery}.rs`; early sales in [crates/engine/tests/exits.rs](../../crates/engine/tests/exits.rs) |
| SQLite persistence, WAL durability, migrations, daily risk | [crates/engine/src/storage.rs](../../crates/engine/src/storage.rs), [crates/engine/src/storage/risk.rs](../../crates/engine/src/storage/risk.rs) | `crates/engine/tests/{session,strategy_storage,paper_storage}.rs` |
| Synchronous source state, freshness, coverage | [crates/engine/src/sources.rs](../../crates/engine/src/sources.rs) | [crates/engine/tests/sources.rs](../../crates/engine/tests/sources.rs) |
| Live provider adapters (Kalshi, BRTI, Coinbase, Kraken) & transport | `crates/runtime/src/providers/{kalshi,kalshi_orders,coinbase,kraken,discovery,signing,transport,source,budget,memory,wire}.rs` | `crates/runtime/src/providers/tests.rs` and inline `kalshi_orders::tests` (V2 single-book `bid`/`ask` IOC schema, hard HTTP 400 refusal, training-wheels caps, lost-reply paginated reconciliation) |
| Mounted-file/env Kalshi credentials | [crates/runtime/src/provider_credential.rs](../../crates/runtime/src/provider_credential.rs) | Inline tests in `provider_credential.rs` |
| Observed paper driver, restart loop, controlled check | [crates/runtime/src/paper.rs](../../crates/runtime/src/paper.rs), [crates/runtime/src/lib.rs](../../crates/runtime/src/lib.rs) | Inline tests in `paper.rs`; [scripts/verify-paper.py](../../scripts/verify-paper.py) |
| Parallel Strategy Arena & shared feed fan-out | [crates/runtime/src/arena.rs](../../crates/runtime/src/arena.rs) | Inline `arena::tests` (fan-out, overflow isolation, parallel accounting, pause held across runs and a killed process, workspace lock) |
| Observed tick recorder & fast deterministic replay | [crates/runtime/src/replay.rs](../../crates/runtime/src/replay.rs) | Inline `replay::tests` (exact decimal roundtrip, disk/age pruning, live-vs-replay parity) |
| Compact tape: every read stored as delta lines, crash-tolerant reading | [crates/runtime/src/tape.rs](../../crates/runtime/src/tape.rs) | Inline `tape::tests` (exact roundtrip of randomized feeds, segment order, truncated and damaged segments) |
| Strategy loop evaluator (chronological holdout, KEEP/DISCARD) | [scripts/strategy-loop-eval.py](../../scripts/strategy-loop-eval.py) | [tests/strategy-loop-eval.test.py](../../tests/strategy-loop-eval.test.py); [playbook](strategy-loop.md) |
| Scoring a round by days, with a sealed holdout | [scripts/score-round.py](../../scripts/score-round.py) | [tests/score-round.test.py](../../tests/score-round.test.py), run by `strategy-loop-eval.test.py`; [playbook](strategy-loop.md#score-a-round-by-days) |
| Workspace backup rotation, restore, storage inspection & history export | [crates/runtime/src/backup.rs](../../crates/runtime/src/backup.rs); consistent copy and restore fence in [crates/engine/src/storage.rs](../../crates/engine/src/storage.rs) | [crates/runtime/tests/backup.rs](../../crates/runtime/tests/backup.rs); live fence in `crates/engine/src/lib.rs` tests |
| Container HTTP API & Strategy Arena web dashboard | [crates/runtime/src/http.rs](../../crates/runtime/src/http.rs), `crates/runtime/src/dashboard/` | Inline `http::tests` (endpoints, validation, pause/stop fencing, secret-free guarantee); past runs and totals in [crates/runtime/tests/past_runs.rs](../../crates/runtime/tests/past_runs.rs); [tests/dashboard.test.mjs](../../tests/dashboard.test.mjs) |
| Linux container CLI daemon (`paper-run`, `arena`, `dashboard`, `replay`, `validate`, `check`, `storage`, `export`, `backup`, `restore`) | [crates/metten/src/main.rs](../../crates/metten/src/main.rs) | `scripts/verify-paper.py`, [Dockerfile](../../Dockerfile), [docker-compose.yml](../../docker-compose.yml) |
| CI & verification helpers | [.github/workflows/checks.yml](../../.github/workflows/checks.yml), [.github/workflows/codeql.yml](../../.github/workflows/codeql.yml), [scripts/check-staged.py](../../scripts/check-staged.py), [scripts/code-loop-gate.sh](../../scripts/code-loop-gate.sh) ([code loop](code-loop.md)) | `tests/{check-staged.test.py,paper-runner.test.py,examples.test.mjs}` |

## Key symbols in `crates/engine/src/strategy.rs`

- Series & assets: `MarketSeries` and `Asset`, the one table of supported Kalshi series; every provider name, window and saved series ID is looked up from it
- Grammar & validation: `Document`, `Decimal`, `StrictJson`, `ValidatedStrategy`, `resolve_measurement`, `validate_option`
- Exits: `ExitSpec`, `validate_exits`, `choose_exit`; `POSITION_GAIN` is the held side's bid less the average price paid
- Explanation & history sizing: `explain`, `Requirements`, `history_bytes`
- Evaluator & lifecycle: `RunContext`, `AdvanceBatch`, `EvidenceChange`, `Evaluator`, `SliceControl`, `SliceResult`
- History & rolling series: `History`, `Series`, `Pending`

## Connected boundaries

- **Observed paper run:** `metten paper-run` → `ContainerSession::open` → `Engine::strategies(Save)` → `ContainerSession::connect_source` → `paper::paper_run_with_stop` → `NativePaper` / `Observed::step` → `Engine::paper_input` → SQLite WAL commit → `SIGTERM`/stop file → `ContainerSession::shutdown`.
- **Selling before settlement:** `Evaluator::choose_exit` → `paper::Run::input` (`Leg::Exit`) → `Recorder::paper_exit_intent` → dispatch marker → `Venue::sell` → `paper_finish`, in table `paper_exits`. After a restart `NativePaper::reopen` → `Engine::paper_reopen` watches the stopped run's holding. `ledger::score_markets` and the dashboard's `realizedNet` add sales to settlements.
- **Several series at once:** `SourceFeed` holds one isolated feed (connections, books, schedule, memory) per series, the arena one `FeedHub` per series, and each `Frame` and recorded line names its series; `paper::replay_observed_frames` keeps only the strategy's own.
- **Past runs on the dashboard:** `GET /api/strategies/<slug>/runs[?before=<run>]` → `DashboardState::past_runs` → `ledger::KeptRuns::read` → `metten_engine::RunReader` (one short read-only snapshot per run, never the running engine's lock) → `ledger::score_markets`, as `backup::export`. A run is scored again only when its `RunSummary` changed. `/history?run=<id>` opens one run's markets. `/api/status` never takes this path.
- **Kalshi metadata resilience:** `Kalshi::decode` (`crates/runtime/src/providers/kalshi.rs`) enforces outer envelope, `sid`, and `seq` continuity on `market_lifecycle_v2`, logs & ignores unknown informational event types as `Event::Heartbeat`, and bounds per-market trade dedup entries (`MAX_MARKET_TRADES`).
