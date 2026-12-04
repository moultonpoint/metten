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

Status: the Full Send review found further rollover and recovery defects after
the earlier checked snapshot. Their corrections and current evidence are in the
[Full Send review](#full-send-review--3-december-2026) below. Formal unavailable
reviewer slots remain disclosed. No authenticated observed-data paper run has
started.

Current delivery instruction: the owner's renewed **Full Send** request supersedes
the earlier open/unmerged handback below. Complete validation, the remaining
Sol review and publication, then merge only if the full merge gate passes.
The packaged GUI check is now recorded in round 4 below. Physical wake and
real-feed behavior remain unverified; no additional provider or credential
authority is inferred from this request.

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


### Full Send review — 3 December 2026

Full Send authorizes completing and merging #95 when its proof, review and CI
pass. Published-instruction discovery was refreshed at 2026-12-03 22:12:48 UTC
and again at 23:24:17 UTC: origin's default remains main at 600873a. The root
entry and verification procedure were rechecked; the previously read applicable
standards and contracts at that same immutable revision remain authoritative.
Selected code HEAD was ad0b94fe, with only the corrections below in tracked
files and unrelated untracked .claude/ preserved.

Sol-loop round 1 used GPT-6.2 Sol on Max, via T3's codex provider. It returned
CHANGES. Usage was not exposed. The lead reproduced the reported failures and
kept the corrections in their existing owners:

- S1, blocker: a conflicting deferred final result could pay after reopen.
  The existing market reason now durably identifies the dispute, excludes that
  market from settlement/qualification and leaves unrelated holdings payable.
  Recovery also recognizes an old persisted conflict when its receipt or run
  error retains enough evidence. An old explicit check without daily limits
  that retained neither a conflict error nor a settlement receipt cannot be
  retrospectively distinguished; new conflicts persist their market identity.
- S2, blocker: retirement discarded closing coverage, and a missed successor
  could leave an expired engine source slot. Coverage is now delivered through
  close before retirement; an explicit close advance frees the slot even if a
  coverage input already reached that time. Both native regressions failed
  before correction and passed afterward.
- S3, blocker: the first 250 ms poll could discard a schedule verified before
  the opening. Durable Go now retains that schedule, uses the source owner's
  clock, and starts its listener before spawning playback. Prices initialize at
  the actual read. The native regression buys at run ms 150 after the actual
  post-opening quote, and buys nothing after an intervening continuity loss.
  A deferred initial read retains its subscription without advancing time;
  that regression also failed before correction and passed afterward.
- S4, should: a successor's empty book side discarded healthy current-market
  intervals. Missing liquidity now expires only its binding at receipt time.
  Genuine gap/overflow cases still discard continuity. The three-mode native
  regression covers a purchase, a real gap and actual buffer overflow.
- S5, should: the latest-price cache retained expired ticker entries. It now
  retires market-scoped cached values with the source slots, preserving queued
  pre-close changes. The real-decoder regression traverses eight rollovers.
- S6, should: a stale book lease could be rejected against a newer book before
  ordinal classification. The existing recorder now classifies stale/replayed
  renewals first; new ordinals still validate book identity before consumption.
- S7, nit: the source guide now marks the old Coinbase skipped-ID behavior as
  historical and names the current gap detection.

No dependency, schema, strategy threshold or public interface was added.
The Frame value now represents scoped absence, and the existing source reader
creation is reused for ordinary and deferred reads. Owning engine/native
contracts describe these changes. The affected checks below passed; the next Sol review is pending. Earlier CI
on ad0b94f does not cover these corrections.

The packaged app's prior headless check passed all nine synthetic cases again.
An isolated GUI launch made no run or attempt. Native window capture was blocked
by the locked macOS session, so the owner was asked to unlock it. A cooperative
quit of the exact owned app was requested; its parent observed exit 0 before
removing only the owned temporary workspace. No live owner or executable was
replaced. GUI behavior remains unverified pending an unlocked session. No new
credential, provider, account, order or money action was performed.


Full Send corrective source was exported and checked as immutable staged tree
`a15ea73dab0c1becc61fbe89fb53a5f5c8e7d88a`. Full release workspace passed:
185 native cases (one existing Keychain case ignored), engine library 39,
interruptions 25, observed 21, paper 36, paper storage 9, recovery 16, session 6,
sources 36, strategy 63 (two explicit release cases ignored), strategy storage
10. Both explicit full-hour release strategy cases then passed on the same
staged tree. The release library includes the combined ordinary/observed
processing and heap oracles. All-target, whole-workspace Clippy with warnings
denied passed on that exported tree. Cargo checks ran serially. Formatting and
staged whitespace passed. Frontend lint and all 53 tests passed again; Python
credential-runner unit/self-checks, seven paper-runner and five staged-runner
tests passed again. These record updates change documentation only; checked
runtime/test bytes are unchanged. Package rebuilding and the next Sol pass are
still in progress; GUI and authenticated real-feed limits above still apply.


#### Round 2: recovery completion and Go handoff

GPT-6.2 Sol on Max returned CHANGES on staged tree 49cbeae1. S2 and S4–S7
were resolved. S1 and S3 stayed open; S8–S10 identify the remaining Go failures.
The reviewer ran independent controlled probes without changing repository
files. No usage total was exposed. The lead reproduced all four failures in
focused tests before applying these corrections:

- S1: with no daily limits, a contradictory deferred result arrived while its
  retry lookup remained hidden. Reopen confirmed that purchase, overwrote the
  market reason and credited an extra simulated $7 (10515810000 instead of
  9815810000 cash). Purchase-check and outcome updates now preserve the durable
  dispute reason while still recording genuine purchase debits. The existing
  legacy classification runs before recovery can replace its run/receipt
  evidence. The extended public test covers a lookup hidden until reopen,
  identifiable legacy records at that boundary, repeated checks, and no resend.
  Explicit settlement checks still refuse an unresolved purchase, and daily
  report conflicts remain blocked; those controls are preserved.
- S8: a reference accepted between the Go peek and the first listener existed
  only in the later snapshots and was ignored. Changed snapshot metadata is
  now applied at that read's horizon after queued metadata. The regression
  purchases at run ms 200, when the listener initializes the official reference
  and price, instead of inventing earlier history.
- S9: a previous reader's teardown left loss flags that discarded a healthy
  Go-known opening. Reader teardown and fresh-subscription setup now reuse the
  existing Paper owner's bounded cleanup, retaining current facts and epochs.
  Loss during an active subscription still fails closed; the gap control passes.
- S10: a delayed processing horizon could assign Go before an opening already
  past when the command arrived. Frame now carries the source-clock read stamp
  separately from its processed-through horizon. The Go snapshot primes only
  its known schedule at that command stamp; price/history initialization stays
  bounded by actual accepted evidence. A regression starts Go 150 ms after the
  opening with a horizon 100 ms before it, and confirms no entry, attempt or
  cash change. The pending-receipt test checks the source adapter's separate
  read clock as well as its held-back evidence horizon.

The three Go regressions failed on round-2 behavior, then all six Go/admission
cases passed in debug. The expanded dispute/reopen test passed after correction.
No dependency, schema, engine public API, strategy threshold or evaluator
allocation changed. The existing Frame boundary gained one clock stamp;
source-reader cleanup and recorder updates remain with their existing owners.
Full affected checks, rebuilt package and round-3 review are pending. The prior
package passed its nine headless checks, but does not cover these new edits.
The owner unlock question remains pending; no GUI or new provider/credential
work has occurred.


The first combined release attempt on tree 47caa377 passed all 188 native,
39 engine library, 25 interruption, 21 observed, 36 paper, 9 paper-storage and
16 recovery cases, then exposed a regression in the ordinary Quit/write-lock
test. Putting legacy classification in the shared stop method performed an
unneeded write during Quit and masked its original database-lock error. The
classification now has a startup-only recorder operation called by Engine::open
before stopped-boundary/reconciliation work. The original stop method is
unchanged. This additional private operation is justified by that demonstrated
lifecycle boundary; the code map and engine contract name its caller/checks.

The Go freshness gate also uses the command's read stamp, so an old processed
view cannot make a required feed appear recently heard. The extended admission
case failed with the old horizon-based check and is covered by the focused Go
suite. Final discovery at 2026-12-04T00:12:25Z again returned published main at
600873a; guidance is unchanged and its pinned source reads are reused.


Owner delivery instruction: **leave PR #95 open and unmerged**. The owner chose
this option instead of unlocking the Mac for GUI inspection. Finish validation,
review and publication of the existing corrections, retain the GUI limitation,
and do not merge or close #91. No further unlock is requested for that handback.

Full release workspace passed on staged tree
f63b0b6c474f03943b141e5dbb1997faaa823089: 188 native and 261 engine cases,
including the previously failing Quit case. Whole-workspace/all-target Clippy
with warnings denied passed there. Debug recovery 16 and session 6 also passed,
as did the focused Go/admission cases.

A further S10 continuity regression reproduced an active loss flag being consumed
while a pending receipt held the evidence horizon before Go. Observed now keeps
six fixed pending flags until it can process that horizon; it grants neither
clock progress nor evidence during the delay. The held-horizon regression failed
before the correction and all seven focused Go/admission cases passed afterward.
Only native paper code/tests and documentation changed after f63b0b6c; its engine
suite is reused unchanged. Final complete native release, Clippy and packaged
checks are pending for this last native correction.


Final pre-review source: staged tree
1247162017e7a991ab9ed12372cd6fd264292a36. Complete native release passed 189
cases (one existing Keychain case ignored), whole-workspace/all-target Clippy
with warnings denied passed, and both explicit full-hour release strategy cases
passed on that exported tree. The engine integration/library bytes are unchanged
from the passing full f63b0b6c workspace (261 engine cases); only the native
pending-loss correction and documentation differ. Cargo checks ran serially.
The application rebuilt from these source bytes and its nine synthetic headless
paper checks passed. Executable SHA256:
f56030b9595c76ab1ed6ee0d380f563466e0c979d71d8ecb4edcf71061230d07.
No GUI process was launched; the headless verifier observed exit and cleaned
its owned workspace. Formatting and staged whitespace passed. The 53 frontend
checks/lint and Python runner checks remain passing evidence on unchanged files;
the final bundle rebuilt/typechecked the frontend. These additions change only
this verification record. Round 3 will review the current behavior diff before
publication. The owner's open/unmerged instruction and evidence limits remain.


#### Round 3: reference identity and wake-clock publication

GPT-6.2 Sol on Max returned CHANGES on tree 227cdef6. S1, S8–S10 and S3's
original schedule loss were resolved; S2 and S4–S7 retained their dispositions.
The reviewer independently reproduced two further unwanted simulated $0.4168
debits. No usage total was exposed. These are market-identity and wake/publication
state blockers, so sol-loop's state/concurrency exception permits extending the
review budget to at most five rounds; round 4 checks these corrections only.

S11: the first verified reference was cached only after an evaluator binding
was updated. An ask-only strategy therefore ignored a changed reference. The
existing reference-recording block now precedes binding filtering and records
the first verified value even with no reference binding. The lead's Go regression
failed with a purchase before correction, then passed with no participation,
attempt or cash change. No new state or rule-specific branch was needed.

S12: a source monotonic epoch could lag wall UTC after wake, before the metadata
task published its rebase. Go now uses wall UTC; a source/read discrepancy beyond
the existing MAX_INTAKE_AGE bound withholds the frame until that same rebase path
catches up. Event ordering retains the processed-through horizon. The lead's
source-boundary regression failed when the unreconciled clock exposed a frame,
then passed for forward/backward discrepancies, both peeks and reads, recovery
through the ordinary rebase path, and refusal of the old view afterward. Two
existing controlled receipt fixtures now move their UTC anchor with their
one-second monotonic offset. All eight Go cases and sixteen source cases pass.

The installed rustc is 1.100.0 at
0ef1bc386059596dada8fb65b50425aab2ea637a. Its pinned [Apple clock implementation](https://github.com/rust-lang/rust/blob/0ef1bc386059596dada8fb65b50425aab2ea637a/library/std/src/sys/time/unix.rs#L47-L66)
uses a monotonic clock that pauses during sleep. This source check and controlled
clock simulation do not prove physical wake, GUI or real-feed behavior. Those
limits and the owner's open/unmerged instruction remain unchanged.

Discovery at 2026-12-04T01:12:21Z again returned main at 600873a. Applicable
published guidance is unchanged; pinned source reads are reused. Only native
paper/source code, their tests and owning documentation changed since round 3;
the engine checks on unchanged f63b0b6c and the unchanged frontend/Python checks
remain reusable. Complete native release, final Clippy/package and round 4 are
pending at this checkpoint.


Round-4 complete native release passed 191 tests (one existing Keychain case
ignored) on exported tree 21b285adf4f0bac5b2e27635a909724c0c9ce356. The engine
bytes remain those of the passing f63b0b6c workspace (261 cases); frontend/Python
checks remain unchanged. Final Clippy, package verification and focused review
are next. A subsequent Observed ownership-comment correction describes admitted
identities as well as sent values; it changes no behavior or test logic.


Final round-4 local proof: native release 191 passed on 21b285ad, and all-target,
whole-workspace Clippy with warnings denied passed on d5590132. Only the noted
ownership comment and work-record prose differ between those trees. The final
app built and all nine headless paper checks passed; executable SHA256
f831b6d6f662c40ec734287f4a9c729aacbc96f0b701586560cb480a621e4252. The verifier
observed exit and cleaned its owned workspace. No GUI process was launched.
Formatting/staged whitespace passed; unchanged engine, frontend and Python
checks remain the evidence above. These additions change this record only.
Round 4 will check S11/S12 and the changed code before publication; no approval
or CI on these staged corrections is claimed yet.

#### Round 4: reconnect with an already stale source clock

GPT-6.2 Sol on Max returned CHANGES on tree 23d8a16. S11 and the original S12
stale-frame admission were resolved. S13 remained a blocker: a metadata task
started after wake could compare two fresh clock samples while retaining an old
source anchor, leaving paper reads blocked indefinitely. The independent
loopback probe accepted two references without moving that anchor.

The expected correction stays in `run_metadata`, the existing source-clock
rebase owner. It now compares wall UTC with its retained source anchor using
the existing two-second discrepancy bound, before and after metadata work.
The existing rebase, invalidation and revalidation paths handle recovery. No
threshold, runtime state, dependency or interface was added. The maintained
controlled-server check reuses the ordinary metadata test's setup: a 65-second
stale anchor failed before the correction with paper still stopped, then passed
with a rebased anchor, two verified references and readable paper evidence.
The ordinary slow-result case must still complete without rebasing. Physical
sleep/wake and real-provider recovery remain unverified.

Discovery on 4 December 2026 at 01:50:49 UTC again returned `main` at 600873a.
The root entry, verification procedure and maintainability standard were
rechecked; the unchanged pinned source reads above are reused. The published
tree still contains no nested instructions. Selected HEAD remains ad0b94fe;
the staged review corrections and unrelated untracked `.claude/` are preserved.
Complete final native, Clippy, package checks and round 5 are pending for S13.

Final S13 candidate proof: all 17 debug source checks passed, including stale
anchor recovery and the ordinary slow-result control. Complete native release
passed 192 tests (one existing Keychain case ignored), and whole-workspace,
all-target Clippy with warnings denied passed on exported tree
8037f6981f62563740ac40b65909f2f30c8d3ae3. Rustfmt then restored its multiline
layout for one expression; tree 9ad15a75 differs only in that layout. Formatting
and staged whitespace pass. Engine source/tests are byte-identical to the
passing 261-case f63b0b6c tree; frontend and Python files are unchanged from the
passing evidence above. Those checks and the two explicit full-hour cases are
reused. Cargo checks ran serially.

The final app rebuilt and passed all nine synthetic headless checks. Executable
SHA256: 47cbfac932d0ec1ce1e18fad54f9470a4c6f3902e27747e7afb9aef02241e671.
The lead then inspected that bundle's actual window in an isolated test
workspace: loaded, previewed and saved the learning example; selected the
observed-data option and saw Go refused with the instruction to connect Kalshi;
ran the synthetic example; confirmed the 20× clock and journal origin labels,
Pause, Resume and retention of Stop after this market; and observed the run
stop after its market with a $2.6313 simulated debit, $10 payout, $7.3687 net
and $107.3687 cash. The same workspace reopened stopped with that receipt,
accounting and history retained and every source disconnected. The owned
launcher observed both exits as zero and removed its disposable workspace;
the executable hash was unchanged. No provider connection or credential action
was performed. Screenshots and accessibility observations establish this
bounded GUI workflow; they do not establish real-feed or physical wake behavior.
Round 5 will check S13 and the changed code before publication.

#### Round 5: rebase and reconnect ordering

GPT-6.2 Sol on Max returned CHANGES on e5fa231f. It ran all 17 source cases
from the release binary and resolved the original S13. Two source-traced cases
remain: S14, a wake across close can revalidate an expired market and terminate
metadata polling; S15, a rebase can revoke the token on a queued reconnect Open
notice. Neither new counterexample was executed by the reviewer.

The lead is testing the shared premise before another correction: publishing a
clock rebase alone restores a usable source session. The discriminating checks
are a 65-second gap crossing close, with the old market finalized, and an Open
notice issued while the stale anchor is being replaced. The expected change
path remains the native source owner, its existing market retirement and
connection startup, with controlled source tests. No extra provider check,
engine API or runtime state is planned. The five-round review budget is spent;
this verdict is not approval, and no further review round or push is authorized
by the loop alone.

Both counterexamples reproduced. S14's controlled-server regression failed
because metadata became terminal after an expired market returned finalized.
S15's existing source-worker/notice path failed to open the connection when the
metadata rebase revoked its captured Book token. The latter first extracted the
existing post-handshake view selection without changing its behavior, then
drove the same rebase/Open ordering through the real worker.

The shared premise was false: recovery also needs retirement in the original
UTC coordinates and publication before a reconnect captures tokens. S14 now
moves only expired descriptors onto the new clock with existing ReplaceMarket
and Advance events before publishing it, and refreshes their ticker caches.
No engine API or alternate source owner is added. The existing discovery path
refills the freed slots; the test checks that the recovered current opening
retains its original UTC time and remains before the read, rather than moving
the missed opening into the future. S15 uses one private, bounded view wait at
the two existing connection context reads. It requests any necessary existing
rebase, waits for publication and only then captures tokens for Open. No new
lock, queue, option or runtime state is added. All 19 focused source cases pass,
including both regressions and the ordinary slow-work control. Complete final
native, Clippy and package checks remain pending on these corrections.

Final local S14/S15 proof: complete native release passed 194 cases (one
existing Keychain case ignored), and workspace/all-target Clippy with warnings
denied passed on exported tree 7126244a739629dfdc720c39baaac3af05093c11.
The final retirement batch advances once after processing both possible slots;
the reconnect context drops its view immediately after copying the needed
facts. Formatting and staged whitespace pass. The unchanged engine source/tests
retain the 261-case and two explicit full-hour evidence above; frontend and
Python files remain unchanged from their passing checks.

The corrected app rebuilt and passed all nine synthetic headless checks.
Executable SHA256:
a9475039e9f1a617056dc04881cde9150bb38737cb5de732d2440b8e30f9edac.
The renderer, native dispatcher and paper GUI paths are unchanged from the
direct GUI proof above, so that bounded workflow is reused. No GUI or real-feed
claim is made for the new reconnect behavior; the controlled source-worker
regressions are its direct evidence. Physical wake and authenticated feeds
remain unverified. The packaged verifier observed exit and removed its owned
workspace. No source, credential, account or real-money action was added.

Discovery at 2026-12-04T02:31:07Z again returned published main at 600873a;
guidance is unchanged and its pinned source reads are reused. The lead reviewed
the final diff. All review corrections remain within #91; no next issue or
storage expansion was started. The five Sol rounds used GPT-6.2 Sol on Max;
execution was verified, usage was not exposed. Their last verdict remains
CHANGES. S14/S15 are corrected and locally checked but lack independent
approval on this final behavior. The next decision is one additional focused
Sol round or an open/unmerged handback. No new round, push or merge has occurred.

#### Owner-authorized focused round 6

The owner selected "Allow one focused review" after the five-round budget
ended. This authorizes exactly one additional GPT-6.2 Sol review on Max, limited
to the S14/S15 corrections, then continuation through CI and merge if the full
gate passes. Local candidate is 7a7befd7ad7e3a705d3d7fe21933785e5f227924;
it differs from the checked 7126244a source only in final verification prose.
No new behavior or broader review scope is authorized by this extension.
Fresh discovery at 2026-12-04T02:38:19Z still returned main at 600873a;
published guidance is unchanged and its pinned reads are reused.

Round 6 returned CHANGES on 7a7befd. GPT-6.2 Sol on Max independently ran all
19 source cases and four loopback provider cases; all 23 passed. S15 was
resolved. S14 remained open: a rebase just before close could leave unexpired
descriptors on the old clock, then a handshake crossing that close could make
the first metadata read terminal. The reviewer traced this case but did not
execute it. Its consulted guidance was complete and no source edits occurred.

The remaining premise is explicit: an unexpired descriptor can stay in the old
coordinates until revalidation. The lead is checking it directly by asserting
that a rebase preserves every retained market's original UTC opening/close in
both clock directions, and by delaying the existing reconnect context four
seconds across the close before starting the real metadata task. These extend
the existing controlled checks; no broader feature is added. The owner-approved
sixth review is spent and is not approval to push or merge.

Both checks failed on the reviewed behavior: the retained UTC times moved by
65 seconds, and the four-second handshake case made metadata terminal. The
correction removes the expiry-only filter. Both retained descriptors move to
the new clock before publication, ordered by opening and reversed when moving
later so each replacement preserves the existing overlap check. The existing
Advance then retires whichever markets have closed. This preserves the original
UTC opening and close for every retained market, including those that close
during the handshake; it adds no API, persistent state or validation exception.
All 20 debug source cases pass, including the invariant in both clock directions,
the before-close/after-close cases and the slow-work control. Final complete
native, Clippy and packaged checks are pending on this correction.

Final local correction proof: native release passed 195 tests (one existing
Keychain case ignored), and whole-workspace/all-target Clippy with warnings
denied passed on exported tree 0d188e4378c361883ad181f4c68d3018f3425410.
Formatting and staged whitespace pass. The unchanged engine, frontend, Python
and bounded GUI evidence above is reused; no new GUI, physical wake or
authenticated-feed claim is made. The app rebuilt and all nine synthetic
headless checks passed, with actual process exit and owned-workspace cleanup.
Executable SHA256:
b63fcfa5c6dfcad13e13afa0f0ec22164532894f84bb45402c23f28d0e0304db.

Fresh default discovery at 2026-12-04T02:58:58Z still returned main at 600873a;
the pinned guidance is unchanged. The lead reviewed the final diff. The runtime
correction only removes the expiry filter and orders the two existing slots;
the added code is primarily the failing-before/passing-after timing case and
the UTC invariant in the existing clock test. S15 retains its round-6 resolved
disposition. S14 is locally corrected and tested, with independent approval
still outstanding. No seventh review, correction push or merge has occurred.

The owner subsequently authorized up to two further S14-only reviews, stopping
as soon as the correction is approved, then continuation through CI and merge
if the full gate passes. This permits rounds 7–8 at most and does not expand
the issue or authorize other review work. Round 7 uses local candidate 39e5995;
only this authorization prose follows its passing evidence. Fresh discovery at
2026-12-04T03:04:21Z still returned main at 600873a; pinned guidance is unchanged.

Round 7 returned **APPROVE** on 39e5995. S14, the final open finding, is
resolved. GPT-6.2 Sol on Max independently ran the five focused release cases,
including both clock directions and the four-second reconnect across close;
all passed. It verified that the tested source matches the candidate and only
authorization prose followed it. The reviewer independently traversed the
published root and applicable guidance; no required source was missing. Its
issue/decision evidence came from the brief and local record. Physical wake,
authenticated feeds and new-head CI remained outside that review.

The loop ends at seven rounds; the authorized eighth round is unused. S1–S13
and S15 retain their prior resolved dispositions, and no blocker or should
remains open. All seven rounds executed GPT-6.2 Sol on Max; usage was not
exposed. The lead has no remaining concern on the approved behavior diff.
The final source remains the checked 0d188e43 / 39e5995 source; these additions
are verification prose only. Final discovery at 2026-12-04T03:09:48Z again
returned main at 600873a, so published guidance and existing evidence remain
applicable. Publication and current-head GitHub checks are next; no approval
of authenticated operation or live fills is claimed.

The base diff began at 33 files (+8505/-1100); before this size note it is
33 files (+10333/-1174). Review growth includes the runtime corrections, their
focused regressions and this existing work record. No finding was declined.
