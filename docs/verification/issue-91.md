# Issue #91 verification: review corrections

## Current baseline and owner-approved waiting policy

The authoritative guidance baseline for this continuation is published `main` at
`600873a889c241f1195a589d785a3b14af31eebd`, returned by a fresh
`git ls-remote --symref origin HEAD` on 3 December 2026 at 16:12:01 UTC.
Starting code: `12e3ded445262e72c16d75c0f358a81e680f0a6b`, with the staged
round-3 corrections and unfinished #91 tests preserved. The inherited
untracked content is `.claude/`, preserved. The code base already contains that
published commit, so no rebase or source replacement is needed.

The lead loaded the immutable root `AGENTS.md`, verification procedure,
maintainability standard, code map and issue workflow, then the local product
specification, ADR 0001, contributing checks, engine/native contracts, source
policy, strategy clock contract and paper guide. The published tree contains no
nested `AGENTS.md`. The standing entry rule was delivered in this session's owner
instructions. The source and engine helpers independently refreshed their entry
and linked guidance at the same revision. No coverage of other sessions is claimed.

Expected change path: source worker/transport receipt tracking → the existing
`Frame` boundary → native `Observed::step` → engine source/book admission and
evaluator timing. Tests use controlled inputs through the real source decoders
and public engine. Results use the existing read-only route and unsettled scan.
No dependency, strategy-specific branch or second state owner is planned.
The unapproved four-market minimum is removed while real capacity checks remain.
All corrections implement #91's current acceptance. Owner decision 11 now permits
waiting for data and warm-up inside a market observed from its full opening; it
does not permit missed openings, backdating or a reduction of supported inputs.

Status: implementation and local verification are complete at the final checked
snapshot below. Independent affected review findings are corrected, with formal
unavailable reviewer slots disclosed. The separately authorized public metadata
check is recorded below. No authenticated observed-data paper run has started.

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

## Round 3: ordering, recovery and clock actions

The continuation corrects the completed Sol review of 12e3ded. The failed Claude
review supplies no completed independent result. These changes remain within #91;
none changes the full-boundary entry rule or authorizes a real order.

| Finding | Owning correction | Focused evidence |
| --- | --- | --- |
| Coinbase freshness/recovery | Receipt-dated heartbeat confirmations cap leases; recovery resends the confirmed trade | Native a_coinbase_trade_cannot_extend_its_confirming_heartbeat; source Coinbase confirmation/recovery test |
| Late metadata | Metadata and references retain receipt times | Native an_opening_reference_received_after_open_cannot_backdate_entry; source metadata_reference_receipts_are_not_backdated |
| Queued quote before opening | Transport receipt guard holds back the processed horizon through enqueue and decoding | Source pending_receipt_holds_the_clock_before_enqueue_and_while_queued; a_real_transport_receipt_holds_back_paper_until_the_worker_processes_it |
| Ask crossing | SourceBook applies matching source evidence and depth before evaluation | Engine ask_crossing_uses_the_execution_book_that_caused_it; mismatched-price refusal and identical replay |
| Changed reference/healthy peer | Native caches mirror global market invalidation, then restore previously accepted healthy metadata | Native a_changed_reference_does_not_stop_the_healthy_successor |
| Quiet/recovered prices | Verified current seeds initialize missing bindings without observation numbers or earlier coverage | Native quiet-Go/recovery, overflow and reference-recovery cases |
| Clock-only signal | Cooperative evaluator yields an actionable instant inside explicitly covered time | Engine time_only_purchase_precedes_a_later_ineligible_quote; intermediate_purchase_yields_within_slice_and_memory_bounds compares hold and rolling-average behavior |
| Result before next entry | Covered evaluation advances to result acceptance before accounting changes; settlement precedes later boundaries | Native a_final_result_received_before_an_opening_enforces_its_profit_target, including input-log ordering |
| Result pages/mismatched close | Completion acknowledges the exact ticker/expected-close request after HTTP returns; mismatches remain retryable | Source a_new_result_page_is_not_already_tried; a_mismatched_result_close_is_retried_and_only_completions_acknowledge_the_page |
| No source owner | Monotonic elapsed time advances controls without source evidence; transient deferred views remain distinct | Native stop_after_market_advances_without_a_readable_source_owner and quiet Stop cases |
| Opening-reference history | Verified receipt starts constant coverage through close | Native rolling_opening_reference_warms_up_and_buys, controlled pre-opening reference only |
| Additional admission/lifetime findings | Go matches required sides and does not peek/reparse replays; actual two-market capacity replaces arbitrary four-market minimum; final reader drop releases the buffer | Native Go cases; engine go_accepts_a_strategy_fitting_fewer_than_four_markets; source reader lifetime/reservation check |

Three native regressions were independently reproduced on the inherited code:
an expired Coinbase confirmation bought 10 contracts instead of zero, a late
reference incorrectly permitted participation, and changing one market's
reference caused unavailable_evidence on its healthy successor. The original
source/book crossing and result-page tests also reproduced their failures before
correction.

The first staged engine check used tree
8756c77505a0ffde407c9e89df71f9d31189a28d. Its 39 library tests passed, but
clock_jumps_never_replay_missed_purchase_ticks_or_enter_late failed: a bare Advance
to 150000 ms replayed an earlier opportunity. The remaining stale run was stopped.
The correction opts into intermediate actions only when an explicit coverage fact
spans the prior evaluator frontier through the input target. Bare clock jumps keep
final-target-only purchases. The exact failing case and 12 focused observed tests
then passed. Final full-snapshot checks are recorded below when complete.

The evaluator reserves the new high-water map for at most 128 bindings and charges
its insertion separately. The cooperative oracle measures the same processing and
heap counters as existing resource checks. Prior and incoming books coexist only
during one input, at most 128 each; completion returns to one retained book per
binding. These bounds do not establish production feed capacity or wall-clock
latency. The driver advances covered time per read, not by writing a database
input for every logical millisecond.

## Bounded public Kalshi metadata check

The lead used the owner's existing issue-91 authorization for one bounded
read-only provider check. Exactly seven unauthenticated public GETs ran from
2026-11-30 23:47:16 UTC through 2026-12-01 00:00:25 UTC. They read only BTC15m
market listings/details. No credential, account, balance or order endpoint was
used, and no paper playback or real order was started.

Observed mapping:

- An active market's floor_strike 59677.26 matched its displayed target. The
  market rules compare the final minute's BRTI average with the opening minute's
  reference average. This supports the threshold mapping, not an independent
  reconstruction of the 60 source samples.
- The settled listing returned two markets with status finalized, one YES result
  and one NO result, and their market-close times. The decoder's finalized branch
  matches observed replies. The alternate settled status was not observed.
- The next market,
  [KXBTC15M-26NOV301915-15](https://external-api.kalshi.com/trade-api/v2/markets/KXBTC15M-26NOV301915-15),
  opened at 2026-12-01 00:00:00 UTC. Its reference was null at 23:59:58.200 and
  remained null in the response at 00:00:02.157. At 00:00:25.137 the reference was
  59523.81 and matched the displayed target; updated_time was 00:00:01.138495.
  GET replies are cached, so the response times bound observed availability;
  updated_time is not a measurement of when a client could first obtain it.
- The earlier active market's reference was unchanged across two reads about
  33 seconds apart. This small sample does not establish universal reference
  stability or stability through close.

The [Get Market documentation](https://docs.kalshi.com/api-reference/market/get-market)
warns that cached data can lag. The
[listing documentation](https://docs.kalshi.com/api-reference/market/get-markets)
distinguishes the settled filter from returned market records and describes its
timestamp filters.

This exposes a real contract conflict: full-boundary admission currently requires
all needed values before opening, while the observed opening reference arrived
afterward. The late-reference regression correctly prevents backdating. Reference
strategies therefore cannot be claimed operational on this evidence. The lead
asked the owner whether to observe from the exact boundary and wait for the
reference/warm-up before purchasing, or retain strict entry and explicitly refuse
these strategies. No entry-policy change has been made without that decision.

Unverified: authenticated stream access and lifecycle timing, real Coinbase trade
ID continuity, macOS background behavior, a long soak, an actual observed paper
purchase/settlement and live acceptance/fills. Controlled pre-opening reference
fixtures prove the computation, not availability in a real market.

## Independent Standards and Spec review

Fresh GPT-6.1 Sol reviewers independently reviewed immutable candidate tree
21532dc95f4efc349984f375c5b7761d0fc60de0 against published base 600873a and
independently discovered its instructions. Both reported no missing required
guidance or nested agent instructions.

**Standards:** one supported finding. An observed result with the wrong contract
or close could replace or remove a valid deferred result before the holding query
checked identity. The public recovery regression reproduced this: the saved valid
entry was overwritten with contract "other". The correction checks the registered
market/contract/close before comparing, deferring or clearing results. A malformed
identity remains ignored, preserving the existing public behavior. The new test
covers both wrong contract and wrong close, then confirms the valid seven-contract
holding settles exactly once with cash 10515810000 and no additional submission.

**Spec:** the reviewer proposed a P1 removed-ask fill, but the lead's runtime
reproduction disproved that outcome. SourceWorker already revokes the book gate
when a decoded reading is absent, and SourceState expires and clears that
binding. Native playback observes the changed gate, clears the old cache, and
cannot seed the absent value from the checked snapshot. The raw in-sequence
removal caused zero purchases; restoring real liquidity subsequently permitted
one purchase. The first test failure was an extra, unsupported assertion that
there should be no source revocation, not a fictitious fill. That assertion was
removed; the requested zero-fill and real-recovery checks passed. No production
source change was made for this proposed finding.

The formal four-slot code-review remains incomplete: Standards GLM and Spec
DeepSeek could not run because their configured provider connections are disabled.
No model was substituted. The earlier Claude review also failed at its weekly
provider limit. Two completed Sol axes do not count as four completed slots.

The clarification turn interrupted the first final-check run after 175 native,
39 engine-library and 25 interruption tests passed. An attempted remaining-check
run reused the same Cargo target while a new working-tree regression was being
compiled; its recovery executable therefore did not match the exported tree.
That run is not treated as final snapshot proof. Remaining final checks run
serially, with no competing Cargo build, and reuse only unchanged passing
evidence identified above.

### Checked checkpoint before the owner's waiting-policy decision

The serialized final check of staged tree
574b3668b99cf684c2f15e2519fa3f5913e447ef passed: native 176 tests with the
existing isolated_native_fixed_items test ignored; observed 12 focused tests;
paper 36; paper storage 9; recovery 15; session 6; sources 36; strategy 63;
strategy storage 10; both release strategy cases; formatting and whole-workspace
clippy with warnings denied. The earlier 39 engine-library and 25 interruption
tests passed before the small settlement-identity correction. The unchanged
12-hour rotation case passed in the preceding remaining-check run; it was not
repeated for an identity check that only changes malformed result handling.

The latest native bundle and its nine synthetic packaged checks passed on that
Rust checkpoint. A subsequent one-line frontend correction replaces the obsolete
four-market capacity message with the actual current/next capacity requirement.
Frontend lint, all 53 tests and frontend build passed; a bundle rebuilt with that
wording remains a delivery check. No authenticated/live-feed paper run was started.

Delivery guidance refresh at 2026-12-01 00:25:22 UTC again returned published
main at 600873a. No applicable guidance changed. The continuation is still local
and staged on the original branch, preserving the existing commits and .claude/
content. It has not been pushed as a new PR head or merged.

The owner asked for a plainer explanation of the entry-policy choice. The lead
explained waiting briefly for the target within the same market versus skipping
the entire market. This was a request for clarification, not approval; no entry
policy was changed. Remaining work: obtain that decision, implement its exact
scope, finish affected delivery evidence and update the draft PR. The formal
missing review slots remain disclosed above.

### Owner decision 11 — wait within the monitored market (3 December 2026)

The owner approved: “Yes, wait for the data and keep going. we shouldn't kill a
whole window in the rollover period”. The issue body records this as decision 11,
superseding decision 10's discarded warm-up market. The product specification
and owning contracts now describe this observed-paper exception explicitly.

Expected change path: the observed Run opts its existing SourceState and Evaluator
into monitoring a verified exact opening while inputs or warm-up are pending.
The ordinary source/evaluator APIs retain their strict startup policy. Readiness
gates rule evaluation and purchases, while the actual opening determines the
current market for Stop and daily entry limits. Rotation retains verified market
identities and exact-opening evidence, then rebuilds values/history from fresh
receipts; no missed boundary is replayed. Native playback recognizes the retained
catalog instead of registering duplicate markets. Deadlines, checkpoints, daily
limits and automatic-transition boundaries retain their existing requirements.
No dependency, strategy-name branch or alternate evaluator is introduced.

The native regression first failed on the old behavior: at the verified opening
with no opening reference, history did not mark the market as participated.
Command: `cargo test -p metten a_late_opening_reference_waits_within_the_monitored_window_without_backdating`.
The new native cases also check that a late reference warms up only from its
receipt time and cannot reopen an expired purchase window. Implementation and
final affected verification are pending in this section until actually run.

Focused checks now pass. Engine tests cover the wait matrix, actual checkpoint
latches across a gap, registration replay/refusal without consuming an ordinal,
late/unverified opening refusal, and a qualified version buying on late paper
readiness without opening an automatic live transition. The existing processing
and heap oracle now runs ordinary and observed modes with holds, rolling inputs
and missing-data recovery. The readiness scan handles one raw record per
step; loss cleanup removes one existing temporal record per step, preserves
checkpoint latches and uses fixed cursor fields. These paths retain the existing
4096-record slice and 8 MiB reservation checks; sample counters are not a real-feed
capacity or wall-clock guarantee.

Native opening-reference checks passed, including actual receipt-based warm-up
and refusal after an expired deadline. The capacity regression caught a duplicate
registration after a missed opening: the engine now completes a registration that
causes rotation, while the driver still returned before remembering it. The
driver now records that completed registration before resetting, so it does not
register the same market twice. The regression passed with a purchase later in
an observed window and no purchase in a missed window. Its fixture now fills the
same 128-binding catalog with two 63-binding markets rather than four 31-binding
markets, preserving the normal/missed rotation paths with less simulated time.
The first-opening rotation test also passes with and without a loss on reseeding.
Temporary test-only diagnostics were removed.

The 3 December T3 capability refresh again reports the configured GLM and DeepSeek
provider connections disabled; those two formal code-review slots remain
unavailable, with no substitution. The selected issue retains Connor as assignee
and product/high/ready-for-agent labels. Project stage/Queue membership could not
be verified: the current GitHub CLI token lacks read:project scope. No account or
Project configuration was changed to bypass that read limit.

### Independent affected review and corrections

Fresh independent Sol 6.1 Standards and Spec reviewers read immutable tree
f39425a8d5fcd9515b5e13fcaee8bb964f3e6083, compared with the previously reviewed
21532dc tree, under published guidance 600873a. Both independently traversed the
root instructions and connected source/contracts; no required file was missing.
This affected pass reuses the earlier whole-PR review for unchanged behavior.

Standards found one documentation breach: the strategy timing reference still
stated the strict startup rule without the observed-paper exception. Its two
startup statements now say ordinary evaluator startup, and the reference links
the observed-paper waiting policy. No supported runtime or smell finding was
reported on that axis.

Spec found one P1: the observed readiness scan required every pointwise calculated
value to exist, so a percentage calculation with a zero derived denominator in a
preferred option blocked a valid independent fallback. The public regression
`an_unavailable_pointwise_alternative_does_not_block_an_observed_fallback` first
failed with no purchase. The regression also covers a zero denominator after valid history in a rolling
alternative. Restricting the scan to historical series still blocked that fallback,
so the redundant calculated-value scan was removed. Readiness now checks required
source values and their cumulative startup coverage; mathematical availability
stays local to each dependent rule, including historical alternatives. The regression passed with exactly one purchase
through the fallback at the actual ready time. Source inputs and required history
must still be ready; no new alternative or numeric rule was introduced.

The first full run of f39425a passed native 179 tests (one existing Keychain test
ignored) and all 39 engine-library tests, then was deliberately interrupted during
interruptions tests to fix the review finding. It is not a completed workspace
check. On the same tree, frontend lint, all 53 frontend tests/build, credential
runner self-checks, five staged-runner tests and seven paper-runner tests passed.
Those files are unchanged by the review corrections; their evidence is reused.
Final Rust/workspace, release, clippy and packaged checks follow on the corrected
immutable snapshot.

### Final checked source and delivery (3 December 2026)

Final runtime/test source: staged tree
7b38f4ba60c1834b037975321cec26b2b0047078. Its source was exported by
scripts/check-staged.py and all Cargo checks ran serially, with no competing
build in the shared target. The final evidence additions change this work record
only; runtime, tests, contracts and frontend bytes remain the checked source.
Delivery discovery at 2026-12-03 17:18:29 UTC again returned main at 600873a;
applicable guidance is unchanged, so the pinned source reads/reviews are reused.

| Check | Result and source |
| --- | --- |
| Final full release workspace | Passed on 7b38f4b: native 179, engine library 39, interruptions 25, observed 20 (including UTC midnight and 12-hour rotation), paper 36, paper storage 9, recovery 15, session 6, sources 36, strategy 63, strategy storage 10. The existing Keychain case and two explicit release strategy cases remain ignored in the ordinary workspace invocation. |
| Explicit full-hour release strategy cases | Both passed on 7b38f4b. |
| Final debug observed/resource checks | 19 observed cases passed on 7b38f4b, skipping only the continuous 12-hour case also covered by the final release workspace. The expanded ordinary/observed processing and heap oracle passed. |
| Full debug workspace | Passed on 92bd3dd: the same native/engine suite counts, before removing the redundant calculated-value readiness scan. The affected cases and complete final release workspace above cover the final source. |
| Formatting and Rust lint | cargo fmt --all --check and cargo clippy --workspace --all-targets --locked -- -D warnings passed on 7b38f4b. |
| Frontend and Python runners | Lint, 53 frontend tests and frontend build passed on f39425a; credential-runner unit/self-checks, five staged-runner tests and seven paper-runner tests passed there. Their bytes are unchanged in 7b38f4b. The final app build rebuilt the frontend. |
| Packaged app | Built from 7b38f4b. verify-paper.py passed all nine synthetic headless checks: native dispatch, learning evaluator, finite full/partial fills, fees/settlement, numeric identity/history, stopped reopen, settlement idempotency, lost-reply reconciliation, qualification/transition authorization. No GUI, real credential, account, provider or real-money action was used. |
| Affected documentation | Strategy/source policy links and their destination headings resolve; final staged whitespace and diff reviewed. |

The final ordinary/observed source policy uses cumulative required source coverage
for warm-up. An unavailable calculation, including a rolling alternative with a
past undefined denominator, cannot suppress a valid independent option. The
expanded regression failed for that historical variant under the intermediate
filter, then passed after removing the redundant calculated-value scan. This
also removes one cursor and its scan, without changing ordinary evaluator startup.

Supported affected-review findings: Standards 1 (owning-contract drift,
corrected); Spec 1 (P1 fallback suppression, corrected and reproduced through both
direct and historical alternatives). These are lead-verified dispositions of the
independent first passes, not a claim that the unavailable GLM/DeepSeek reviewers
ran. The code-review skill's four-slot review remains incomplete. PR #95 remains
a draft and #91 stays open; no merge or live-readiness claim is made.

The tested bundle is target/release/bundle/macos/Metten.app. No real-feed paper
purchase/settlement, authenticated stream timing, long real-time soak, macOS
background behavior or GUI behavior was verified. The bounded public metadata
check above does not establish universal reference stability or actual fills.
Untracked .claude/ content and unrelated work remain preserved.
