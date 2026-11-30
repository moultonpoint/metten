# Issue #91 verification: review corrections

## Baseline

The corrections start from `t3/live-paper-run-thread` at `38b830f`, which builds on published `main` at `600873a889c241f1195a589d785a3b14af31eebd` (queried with `git ls-remote --symref origin HEAD` at 2026-11-30 18:52 UTC). [Issue #91](https://github.com/moultonpoint/metten/issues/91) holds the acceptance criteria and owner decisions 1–10. Read: root `AGENTS.md`, the verification procedure, maintainability standard, code map, `CONTRIBUTING.md`, the engine and native contracts, the source profiles and the paper guide. Two independent reviews found the 22 corrections below.

## Expected change path

Native source worker (`source.rs:SourceWorker::process` → `paper_change`, `Paper`) → `SourceView::paper_frame` → `paper.rs:Observed::step` → `Engine::paper_input` → `paper.rs:Run::input` (rotation, Go capacity) → `storage.rs` (settlement label, deferred re-read, replay, `paper_unsettled`). Frontend: `main.ts:paperAction` and the history label. Contracts: [engine](../../crates/engine/src/README.md#observed-data-paper-runs-issue-91), [native](../../src-tauri/src/README.md#observed-paper-runs-issue-91), [source policy](../sources/README.md#observed-paper-policy--30-november-2026), [paper guide](../strategies/paper.md#run-on-observed-market-data).

## Decisions

- **Coherence is arrival order.** Every accepted change since the last poll is applied in the order the source owner accepted it, each before the next is evaluated. A purchase is evaluated against the book shown at that moment; there is no poll-wide batch.
- **One clock.** Heard times and the run's time both come from the source owner's monotonic clock and anchor. A sleep/wake rebase clears heard times and marks every stream lost.
- **Lossless or fail closed.** Up to 128 changes per stream wait between reads; an overflow breaks that provider's connection for paper, like a gap.
- **Quiet polls submit nothing.** Leases renew when within 5 s of expiry while their stream is heard, so an unchanged, heard ask renews about every 5 s. A rule that turns true only with time is evaluated at the next change or renewal.
- **Capacity rotation.** A run rotates at a boundary when the next market's bindings would exceed the evaluator's 128, as well as at 12 hours, releasing the old evaluator first. Go refuses a strategy fitting fewer than four markets (`market_capacity`).
- **Settlement scan.** `Engine::paper_unsettled` lists up to 64 filled, unsettled holdings past close, oldest first. The explicit check waits up to 8 s for the reads it asked for.

## Evidence

| Finding | Correction | Test |
| --- | --- | --- |
| 1 Coherent poll | Changes apply in arrival order | `observed_poll_applies_book_and_rule_inputs_in_arrival_order` |
| 2 Lossless delivery | Bounded per-stream change record; overflow is a loss | `observed_ask_moving_and_returning_between_polls_is_still_observed`, `observed_coinbase_gap_or_dropped_change_breaks_coverage` |
| 3 Coinbase ID gap | A skipped trade ID fails the feed | `coinbase::tests::a_skipped_trade_id_is_a_gap_not_continuity` |
| 4 Clocks | `Frame.now_utc` on the worker clock; rebase clears heard and marks lost | `observed_sleep_wake_rebase_restarts_feeds_and_misses_a_late_opening` |
| 5 Heard per stream | `Paper.heard` per stream | `observed_stalled_brti_lapses_while_the_book_keeps_arriving` |
| 6 Unchanged-ask lease | Book resent with its lease under the same observation | `observed_unchanged_ask_keeps_its_book_current_but_a_retry_needs_a_new_observation` |
| 7 Successor coverage | Coverage starts at each binding's initialization | `observed_run_takes_on_successors_across_a_crossing_poll` |
| 8 Third market | Openings before registrations; `Advance` before registering | same |
| 9 Late opening | Opening seen more than 1 s late is missed | rebase test above |
| 10 Late `floor_strike` | Sent when it first appears | `observed_opening_reference_is_sent_when_it_first_appears` |
| 11 Capacity | Rotation at capacity, old evaluator released first, Go refusal | `observed_run_rotates_before_its_catalog_is_full`, `go_refuses_a_strategy_fitting_fewer_than_four_markets` |
| 12 Settlement scan | `paper_unsettled` replaces the 50-row page | `observed_settlement_wants_closed_holdings_from_the_scan`, engine `the_unsettled_scan_reaches_past_fifty_newer_markets` |
| 13 Wanted list | Past close only; fair order kept across polls | same; `want_results` keeps place |
| 14 Explicit check | Bounded wait; ticker and close checked; deferred applied | `observed_explicit_check_settles_in_one_call`, discovery decoder test, recovery `settlement_waits_for_an_uncertain_retry_and_pays_the_final_holding_once` |
| 15 Same-outcome re-read | Compare outcome and side | recovery test above |
| 16 Observed provenance | `Start::validate` refuses markets or a manifest; fixtures register discovered markets and supply results | `observed_go_refuses_scripted_markets_or_a_manifest`, reworked fixtures |
| 17 Go retry | Replay ignores discovered markets | `observed_go_retry_with_the_same_id_returns_the_running_run` |
| 18 Inputs | Every matching binding; per-source access and data at Go | `observed_yes_and_no_ask_inputs_are_both_supplied`, `observed_go_names_the_missing_source` |
| 19 Labels | `kalshi_final_v1`; provider identity by origin | `observed_run_takes_on_discovered_markets_and_settles_from_final_results` |
| 20 Frontend | Clear on definite refusal; native `origin` | `a definite Go refusal unlocks the settings; an uncertain outcome keeps the same Go` |
| 21 Waste | Nothing submitted on a quiet poll | renewal cadence in the lease test |
| 22 Deletions | `book_token`, `metadata_token`, `no_scenario`, parse-then-wipe and `final_results` removed | compile |

## Checks

Run on the final source, 2026-11-30.

| Check | Result |
| --- | --- |
| `cargo fmt --all --check`, `cargo clippy --workspace --all-targets --locked -- -D warnings` | Passed. |
| `cargo test --workspace --locked` | Native 154 passed, one previously ignored; engine 247 passed, two ignored (the release tests below). |
| `cargo test -p metten-engine --release --locked --test strategy -- --ignored` | Two passed. |
| `npm run lint`, `npm run check`, `npm run build` | Passed; 53 frontend tests. |
| `tests/credential-runner.test.py`, `tests/check-staged.test.py`, `tests/paper-runner.test.py` | 8, 5 and 7 passed. |
| `npm run tauri build -- --bundles app`, `scripts/verify-paper.py` | Built; the packaged synthetic paper check passed. It does not exercise observed data. |

The native rotation test and the engine 12-hour rotation test each step many virtual hours through the debug evaluator and take two to eight minutes.

## Round 2: changes at their receipt times

Two independent reviews of `750bb52` traced most remaining defects to the driver reading a snapshot every 250 ms and stamping what it found with the read's time. Round 2 starts from `750bb52` (published `main` still `600873a`, queried with `git ls-remote --symref origin HEAD` at 2026-11-30 20:48 UTC) and replaces that design. The driver now consumes the source worker's accepted changes, each with its receipt time on the worker's clock, and interleaves them with market openings, closes and rule window edges in time order. Boundaries changed in the [native contract](../../src-tauri/src/README.md#observed-paper-runs-issue-91), the [engine contract](../../crates/engine/src/README.md#observed-data-paper-runs-issue-91), the [source policy](../sources/README.md#observed-paper-policy--30-november-2026), the [paper guide](../strategies/paper.md#run-on-observed-market-data) and the [code map](../agents/code-map.md).

| Finding | Correction | Test |
| --- | --- | --- |
| R1 Receipt times | `Paper.changes` carries each change's receipt; `Observed::step` orders changes, openings, closes and deadlines by time, changes first at one instant | `a_book_change_queued_at_an_opening_is_applied_before_it` |
| R2 Coverage per input | Every input that advances the clock carries every heard stream's coverage; the engine accepts coverage for any connected stream and keeps readiness when coverage rides on new values | `rolling_history_on_coinbase_and_brti_warms_up_and_buys` |
| R3 Time-only rules | `ValidatedStrategy::deadlines` (window edges) and each close are inputs; a read with nothing due submits nothing | `a_one_second_purchase_window_is_not_missed` |
| 1 Rollover read as loss | Continuity counters exclude the worker's own rollover (`Paper.rolled`); the stale-view fence is unchanged | `a_healthy_rollover_through_the_worker_enters_the_successor` |
| 2 Disputed result paid | The incoming result is compared with the deferred one before either pays (run input and explicit check) | `a_result_contradicting_a_deferred_one_pays_nothing` |
| 3 Slow read as sleep | The result read precedes the end-of-pass clock sample; a wall-clock jump during it is still checked | `result_reads_and_floor_strike_rereads_are_ordinary_metadata_work` |
| 4 Stop on a quiet feed | `Advance` at each close | `stop_after_this_market_stops_at_close_on_a_quiet_feed` |
| 5 Go replay drained | A matching committed Go returns first; eligibility is a peek (`paper_frame(None)`) | `a_go_retry_returns_the_running_run_and_drains_nothing` |
| 6 Opening reference | Lacking `floor_strike` re-read at most every 15 s; every reference binding initialized; a changed one revokes the market | the metadata test above; `a_late_floor_strike_is_sent_once_and_a_changed_one_blocks_purchases` |
| 7 Starvation past 64 | `paper_unsettled(.., after)` cursor; the driver advances it once the reader tried the page; the explicit check reads the next page | `the_unsettled_scan_pages_past_sixty_four_older_holdings` |
| 8 Provider close | `final_result` returns the close; a result settles only when it matches the recorded close | `a_result_settles_only_when_its_close_matches` |
| 9 Go checks data | Each requirement and the execution book need an accepted value of that source and field, plus a heard stream | `go_names_the_input_without_accepted_data` |
| 10 Capacity after a missed opening | The engine rotates on a `RegisterMarket` that would not fit; the driver restarts after it | `a_run_rotates_at_capacity_even_after_a_missed_opening` |
| 11 Change buffer | Reserved (6 × 128 × 2 KiB) while a run reads and handed off with each read; loss honored on the first read; records built only when claimed | `an_overflow_on_the_first_read_drops_that_read` |
| 12 Snapshot failure | Clears the buffer and marks it lost; the driver disconnects at its own last time | `an_unreadable_view_loses_the_buffer` |
| 13 Silent explicit check | `kalshi_disconnected` with holdings pending and no Kalshi | `the_explicit_check_settles_in_one_call_or_names_the_missing_source` |
| 14 Kalshi `last_trade` | Recorded limit in the source policy and paper guide; not loosened | `go_names_the_input_without_accepted_data` |
| 15 Trims | Replay market query inside the scripted branch; `clock_multiplier` removed; `Stream::source`, `Stream::provider` and `STREAMS` public, native `STREAMS`, `STREAM_SOURCE`, `STREAM_PROVIDER`, `SOURCE_STREAMS`, `stream_source` and the token literal deleted; `required_sources` folded into the Go check | compile, frontend tests |

Native observed tests feed raw provider messages through the real decoders and `SourceWorker`. Two cases set what the worker cannot produce synchronously on the read itself: the sleep/wake rebase's loss flags and final results read over HTTP (the HTTP path has its own test). Every new native test was run against the old behaviours reintroduced and failed. The earlier hand-built-frame tests were replaced.

### Round-2 checks

Run on the round-2 source, 2026-11-30.

| Check | Result |
| --- | --- |
| `cargo fmt --all --check`, `cargo clippy --workspace --all-targets --locked -- -D warnings` | Passed. |
| `cargo test --workspace --locked` | Native 159 passed, one previously ignored (about 55 s, the capacity test about 36 s of it); engine 248 passed, two ignored (`interruptions` and `observed` about 3 minutes each). |
| `cargo test -p metten-engine --release --locked --test strategy -- --ignored` | Two passed. |
| `npm run lint`, `npm run check`, `npm run build` | Passed; 53 frontend tests. |
| `tests/credential-runner.test.py`, `tests/check-staged.test.py`, `tests/paper-runner.test.py` | 8, 5 and 7 passed. |
| `npm run tauri build -- --bundles app`, `scripts/verify-paper.py` | Built; the packaged synthetic paper check passed. It does not exercise observed data. |

### Round-2 limits

- A reconnect's fresh snapshot that arrives in the same read as the loss is dropped with it, so a quiet book waits for its next change (`shortcut:` in `Observed::step`).
- A `held_for` or rolling value that turns true with time alone is evaluated at the next change or lease renewal, about every 5 s; only window edges and closes are scheduled.
- A Kalshi `market_lifecycle_v2` message for a tracked market is still a metadata loss under the worker's existing policy.
- The capacity test takes about 36 s and the whole native suite about 25 s more in a debug build.

## Limits

- No real Kalshi, Coinbase or Kraken connection was made. The real Kalshi check of `floor_strike` against the market rules text (when it appears and whether it changes), and of the final-result status values (`finalized`, `settled`), remains with the lead before merge.
- Paper outcomes do not prove live acceptance or fills.
