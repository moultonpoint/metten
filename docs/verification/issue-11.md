# Issue #11 verification

## Current evidence index

- [Acceptance evidence](#acceptance-evidence) covers qualification, authorization, transition timing and tested settings.
- [Gate-removal checks](#gate-removal-checks) record which regressions the new tests caught.
- [Local check results](#local-check-results) and [proof limits](#proof-limits) identify the tested source and remaining evidence.

## Baseline

The corrections start at `4fbf5df0ac5b670e22ac7cf6c003ae15daaf9dba` on `t3/next-github-issue`. The worktree had only the untracked local `.claude/` directory. The published instructions came from `origin/main` at `b1fe73c16957f62b90e833e9f6d691691736535b`, resolved at 2026-11-29 22:54:41 UTC and reconfirmed at 22:58:15 UTC with `git ls-remote --symref origin HEAD`. No nested agent instructions apply to these paths. [Issue #11](https://github.com/moultonpoint/metten/issues/11) · [Published baseline](https://github.com/moultonpoint/metten/tree/b1fe73c16957f62b90e833e9f6d691691736535b)

The baseline covers `AGENTS.md`, the published verification, maintainability, code map and issue workflow guides, the implementation plan, the product specification, ADR 0001 and the paper contracts. The recorder reads the market's own committed settlement and attempts, the worker owns opening admission, and the desktop displays the proof and preserves the original Go request. The existing scenario revision identifies the built-in example. It does not independently certify observed provider data.

The settlement follow-up started at `5bfd3623c55a9ec128980088232059da08432bd5` on the same branch. The only untracked path was `.claude/`. A fresh remote lookup found the same published guidance, reconfirmed at 2026-11-29 23:08:43 UTC and 23:11:57 UTC. The follow-up read the published entry, linked engineering guides and triage rules, plus the local code map, implementation plan, product specification, ADR 0001 and paper contracts. GitHub confirmed that all three issue blockers were closed. The recorder's qualification query remains the shared check for the desktop snapshot and transition recording.

The four review corrections started at `19777b4` on `t3/next-github-issue`, with only the untracked `.claude/` directory. A fresh `git ls-remote --symref origin HEAD` query confirmed the same published baseline by 2026-11-30 03:10:09 UTC. The delivery query at 03:19:38 UTC returned the same commit. The round consulted the published root instructions, verification, maintainability, code map, issue workflow and triage rules, plus the local engine and paper contracts, product specification, ADR 0001, implementation plan, and issue #11 body and comments. No nested instructions apply to the changed paths. Issues #7, #8 and #10 were closed. The SQLite recorder owns the shared qualification and transition queries, and both forms of daily entry use the same stored stop policy.

The fill-dispute and live-threshold follow-up started at `2c3bdb8` with only the untracked `.claude/` directory. The 2026-11-30 03:25:16 UTC remote lookup confirmed the same `origin/main` baseline, and the 03:33:51 UTC delivery lookup returned the same commit. This round read the same published instructions and local contracts, plus the code and tests from `178c732`. Both fixes use existing records in the recorder's qualification and daily-risk queries. No nested instructions applied.

The same-day crossing follow-up started at `b7b1500` with only the untracked `.claude/` directory. Fresh `origin/main` lookups at 2026-11-30 03:45:19 and 03:52:57 UTC confirmed the same published guidance. This round consulted the published entry, verification, maintainability, code map, issue workflow and triage rules, plus the local product specification, ADR 0001, engine and paper contracts, implementation plan, and issue #11 and its closed blockers. No nested instructions applied. The recorder's existing transition query and resumption gate handle both thresholds.

## Acceptance evidence

| Criterion | Local evidence |
| --- | --- |
| Confirmed purchase including a partial, resolved accounting, recorded settlement and version isolation. A loss can qualify. | `automatic_transition_records_only_an_authorized_full_opening_after_qualification` contrasts a settled losing partial, no fill and late settlement. `settlement_waits_for_an_uncertain_retry_and_pays_the_final_holding_once` checks unresolved recovery. `schema_seven_paper_receipt_qualifies_its_original_version_after_migration` checks version isolation. `settled_builtin_example_does_not_qualify` and `settled_schema_four_run_does_not_qualify_after_migration` verify the exclusions. `settled_qualification_survives_an_error_in_a_later_market` checks that proof survives an unrelated error and reopen. `conflicting_settlement_revokes_paper_qualification` and `conflicting_settlement_revokes_qualification_without_daily_limits` check that a contradictory settlement takes away proof immediately and after reopen. |
| Paper default and explicit authorization for fixed settings. Only a future full eligible opening can be recorded. | The frontend test `qualification follows the selected version and authorization freezes the displayed Go settings` checks quantity, prices, daily limits and the authorized retry label and payload. The headless native check persists paper-only Go and a separate authorization with no opening for the built-in scenario. The engine transition test checks the first eligible opening and rejects a changed authorization on Go replay. |
| Data gaps, manual control, recovery, daily stops and unsettled exposure take precedence. | The engine transition test covers source gaps, manual stop, pause, daily stop and reopen. It refuses the stopped run's old context. A fresh Go skips the opening before qualification and records the next eligible one. `pause_or_stop_admitted_during_an_opening_fences_the_transition`, `earlier_qualification_cannot_override_an_unsettled_holding` and `daily_stop_resumes_only_at_a_full_opening_next_utc_day` cover the in-flight race, earlier exposure and midnight timing. |
| Tested settings stay visible after edits. Production submission remains unavailable. | The frontend test changes quantity and prices while the original proof stays visible. The engine transition test keeps the run on the paper ledger. Native decode in the bundle rejects a live start and caller-supplied financial facts. |

[Engine paper contract](../../crates/engine/src/README.md#paper-qualification-and-transition-authorization-issue-11) · [Paper guide](../strategies/paper.md)

## Gate-removal checks

| Gate | Observed failure with gate removed |
| --- | --- |
| Final opening fence | The barrier test recorded a transition after Pause. Removing only the Stop check also recorded one after Stop. |
| Exact opening | The worker receives a boundary only from source state at the scheduled open, binds the source clock to the input clock and validates the boundary in the evaluator. The duplicate recorder predicate was removed. Removing input-clock equality let the midnight test record a late opening. Removing the source's exact-opening check caused the late input to fail in the evaluator instead of continuing safely. |
| Earlier holding | The prior-qualification test recorded B while A's settlement was still pending. |

Each mutation was temporary. The synthetic-revision, legacy-model and later-error regression tests also failed when their fixes were reverted individually.

Both settlement-conflict tests failed on `5bfd362` at the assertion that qualification should be absent after the conflict. Each ran separately with `/Users/connormoulton/.cargo/bin/cargo test -p metten-engine --locked --test interruptions <test_name> -- --exact`. The daily-limits case recorded `report_conflict` for the run. The case without daily limits recorded `input_conflict` and retained the rejected settlement in the input receipt, which identifies the disputed market.

The four review regressions used the same exact-test command. Each failed at the expected assertion on `19777b4` with only the test changes applied. Each also failed when its fix alone was removed from the corrected source. All four passed with the fixes restored.

| Finding | Test | Failure without the fix and corrected behavior |
| --- | --- | --- |
| S1. Disputed market | `later_settlement_conflict_preserves_earlier_paper_qualification` | Expected proof for A and got none. The daily-limits path retains the rejected B settlement in `pending_receipt` and moves it to the interrupted receipt on reopen. Both identify the disputed market. Proof for A now survives a dispute on B, including after reopen. The existing A dispute tests still revoke proof with or without daily limits. The run still stops on the conflict. |
| S2. Destination eligibility | `qualified_version_cannot_transition_on_the_builtin_example` | Recorded the built-in example's opening. The same current-model and scenario requirements now apply to the qualifying settlement's run and the destination run. A normal controlled opening with the same prior proof still records. |
| S3. Opening time | `fresh_go_cannot_record_an_opening_before_the_qualifying_settlement` | Recorded A one millisecond before the prior run's settlement. The query now compares the settlement's saved effective time on its run's UTC clock to the destination opening time. Equality passes when SQLite already has the committed settlement. A later eligible opening still records. The reopen case now skips A and records B at the qualifying settlement time. |
| S4. Daily-stop resumption | `transition_after_a_live_daily_stop_requires_next_day_resumption` | Recorded B with resumption off. The test seeds a workspace live daily stop and drives both openings through the public paper engine. The existing daily-stop policy now applies to stops during the authorized Go. Both settings block the same-day opening, and only opt-in allows the opening at midnight UTC. |

The fill-dispute and stricter-limit tests failed on `2c3bdb8` with only the test changes applied. Each failed again when only its fix was removed from the corrected source.

| Finding | Test | Observed failure without the fix |
| --- | --- | --- |
| S1. Later fill dispute | `later_fill_conflict_preserves_earlier_paper_qualification` | The run correctly stopped, but A's proof was absent after the disputed fill on B. A's proof now survives immediately and after reopen. Removing only the fallback for an unattributable conflict let the proof survive when the disputed attempt was removed from the fixture. |
| S1. Same-market fill dispute | `conflicting_fill_revokes_qualification_for_its_own_market` | Removing only the same-market attempt check preserved A's proof after a disputed retry on A. The test seeds a retry alongside the settlement to exercise that inconsistent evidence through public stop, qualification and reopen calls. Ordinary settlement waits for a pending retry. |
| S4. Stricter authorized limit | `transition_after_reaching_authorized_live_limits_requires_next_day_resumption` | A prior settled loss exceeded the new Go's limit and blocked the first opening. The next opening at midnight was recorded with resumption off. The recorder now derives the prior stop from settled live results, using the saved limits and the same resumption check as a recorded workspace stop. Both tests share the opening and resumption assertions. |

An in-memory check of the history query confirmed that a crossing followed by recovery during this Go is retained, a crossing recovered before Go is excluded, and a fresh Go on the next trading day excludes the older day. Admission checks the stop and net result once when the opening and closing share a UTC day.

With the old exclusive date predicate, `transition_after_reaching_authorized_live_limits_requires_next_day_resumption` recorded the same-day opening after recovery from either a loss-limit or profit-target crossing, running each recovery case first in turn. The corrected query blocks both and records the next full UTC-day opening only when the saved resumption setting is on.

## Local check results

The source checks below ran on `60a9b903898d8d2bb7c02615166abc066b79cac5`. Earlier rounds checked `4d2d5af3ae1689e00422a0e6cb98cb0a823be93a`, `178c7327e299f776e1e24947b70b208a4881e6fa`, `26b9a64e20b5fabdc79490787021e3c1aede888c` and `9436f275053eca8dda72ec82c7f58701b7ea9f5f`. This evidence record is a separate documentation commit.

| Command | Result |
| --- | --- |
| `/Users/connormoulton/.cargo/bin/cargo fmt --all --check` | Passed. |
| `/Users/connormoulton/.cargo/bin/cargo clippy --workspace --all-targets --locked -- -D warnings` | Passed. |
| `/Users/connormoulton/.cargo/bin/cargo test --workspace --locked` | 372 passed, 0 failed, 3 ignored. |
| `npm run lint` | Passed. |
| `npm run check` | 51 passed. |
| `npm run build` | Passed. |
| `python3 tests/check-staged.test.py` | 5 passed. |
| `python3 tests/credential-runner.test.py` | 1 passed, with 8 self-check assertions reported. |
| `python3 tests/paper-runner.test.py` | 7 passed. |
| `PATH=/Users/connormoulton/.cargo/bin:$PATH npm run tauri build -- --bundles app --no-sign --locked` | Tauri rejected `--locked` at this position. |
| `PATH=/Users/connormoulton/.cargo/bin:$PATH npm run tauri build -- --bundles app --no-sign -- --locked` | Passed. The second `--` forwards `--locked` to Cargo. Built one unsigned `Metten.app`. |
| `python3 scripts/verify-paper.py target/release/bundle/macos/Metten.app` | Passed. Returned 9 native check markers and verified persisted SQLite after exit. |

## Proof limits

The bundle check is headless. The frontend tests use a controlled document. The built frontend was walked through in headless Chrome at `19777b4` with simulated engine replies: the pre-Go settings and authorization action, the not-qualified and qualified lines, tested settings after edits, and the authorized retry label rendered as intended, and the walkthrough led to the status role on the authorization line. The native window was not captured and WebView invocation was not exercised. Hosted CI results are recorded on the pull request, not here. No live execution occurred. Paper outcomes cannot establish exchange acceptance or future fills. Provider integration and live qualification evidence remain subject to the later release gates and separate owner authorization.

Packaged Paper Start always loads the embedded example, and IPC cannot select another scenario, so no strategy version can gain qualification in the packaged app today. Controlled engine tests are the only qualification evidence, and the current stored-revision denylist for the example must become an explicit provenance allowlist when paper runs can use observed market data. [Native Start](../../src-tauri/src/paper.rs#L189) · [Strict IPC decoder](../../crates/engine/src/paper.rs#L1879) · [Qualification query](../../crates/engine/src/storage.rs#L961)

The recorder checks both the outstanding sent attempt and the retained settlement input because reconciliation can fail before processing that input. It excludes both candidate markets when both records could explain the conflict. A report conflict without either source of attribution still blocks qualification for the run. The daily-risk query uses current and prior trading-day results from the current Go's start day forward, including the settled net already present on that day. Both corrections use existing records. Previously recorded transition openings are immutable.

Two review findings were declined as known limits, both on the cautious side: they can remove a qualification, never grant one. A valid repeat of the qualifying market's settlement that arrives while a disputed fill on a later market is being reconciled is treated as a dispute on the qualifying market. A rejected settlement that names a market the run never scheduled is treated as unattributable, so the run-wide block applies. Neither can occur in the packaged app today; revisit both when paper runs use observed market data.
