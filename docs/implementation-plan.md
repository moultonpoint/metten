# Metten Gen 1 implementation plan

This approved breakdown is tracked in GitHub Issues. The product specification and ADR 0001 remain authoritative. Issue links and native blocking relationships identify the work sequence. Publishing a ticket does not start implementation or authorize trading. GitHub labels describe readiness of the brief, not permission to act on blocked work or access credentials.

Each implementation ticket includes relevant UI, storage, tests and documentation for the behavior it introduces. Earlier slices are developer proofs, not public trading releases; production submission remains unavailable until the integration and release gates are satisfied. Tests should primarily exercise the engine's public controls with controlled clock/source/execution inputs; packaged UI, Keychain and exchange contracts receive focused integration checks. This is the agreed test surface for the planned work.

Engineering owns routine interface and schema details. Do not invent D/F strategies, import old-bot code, or add unrelated markets/features. Live account access, paid services and real-money actions need exact separate authority. All intermediate evidence must be labeled honestly.

GitHub issue bodies own the acceptance criteria and current status. This document is an index, not a second task tracker.

**Current sequence:** the paper-first phase in [issue #99](https://github.com/moultonpoint/metten/issues/99) runs first; its steps and owner decisions take precedence over the sequence below until it is closed.

## Prototype verification scope

Owner-approved 18 November 2026: issues 5 and 6 deliver the read-only source prototype and controlled paper purchase lifecycle using ordinary correctness and bounded integration checks. Sustained-capacity calibration, long frozen qualification and performance/collector investigations belong to issue 16 and are not prerequisites for those prototypes. Historical failed qualification remains failed; no supported capacity or real-provider acceptance is inferred. Existing financial, credential, data-integrity and shutdown protections remain.

## Issue sequence

1. **[Choose the permissive license](https://github.com/moultonpoint/metten/issues/1)** — **completed: MIT selected and applied.**
2. **[Open the Mac app and control a persisted engine session](https://github.com/moultonpoint/metten/issues/2)** — blocked by None. Open a minimal Tauri app, start and pause a controlled non-trading session, and see the persisted result after reopening.
3. **[Save, replace and remove a connection credential securely](https://github.com/moultonpoint/metten/issues/3)** — blocked by 2. Walk through connection setup using a dummy credential stored only in local-only Mac Keychain.
4. **[Import and explain the supported learning strategy](https://github.com/moultonpoint/metten/issues/4)** — blocked by 2. Import one learning-example JSON strategy, inspect its generated explanation, and save immutable versions.
5. **[Connect named sources and display trustworthy market data](https://github.com/moultonpoint/metten/issues/5)** — blocked by 3, 4. Use guided setup to show the supported BTC market and the exact data sources the learning strategy needs.
6. **[Complete one paper purchase through settlement and history](https://github.com/moultonpoint/metten/issues/6)** — blocked by 4, 5. Run the learning strategy in paper mode from the next full market boundary to an accounted-for settlement.
7. **[Complete partial paper purchases without exceeding the objective](https://github.com/moultonpoint/metten/issues/7)** — blocked by 6. Handle partial fills and eligible retries toward the original requested quantity.
8. **[Recover an uncertain purchase without submitting a duplicate](https://github.com/moultonpoint/metten/issues/8)** — blocked by 7. Show an honest paused state after a lost purchase response or crash, then reconcile the original attempt.
9. **[Preserve checkpoints and purchasing safety through feed interruptions](https://github.com/moultonpoint/metten/issues/9)** — blocked by 8. Recover from missing updates, reconnects and sleep/wake without losing observed checkpoints or buying on stale information.
10. **[Enforce daily limits across settlement, midnight and restart](https://github.com/moultonpoint/metten/issues/10)** — blocked by 8. Display trustworthy Metten-only daily results and stop or resume runs according to the agreed limits.
11. **[Record paper qualification and authorize future live transitions](https://github.com/moultonpoint/metten/issues/11)** — blocked by 7, 8, 10. Explain whether a strategy version is live-eligible and capture explicit settings for an optional paper-to-live transition.
12. **[Execute and reconcile Kalshi IOC requests through the shared engine](https://github.com/moultonpoint/metten/issues/12)** — blocked by 5, 8, 9, 10, 11. Connect the shared engine to the current Kalshi order contract with controlled transport and explicit integration evidence.
13. **[Run independent paper tests without slowing live control](https://github.com/moultonpoint/metten/issues/13)** — blocked by 7, 9, 10, 11, 91. Run several paper sessions with independent balances and create a fresh test without deleting history.
14. **[Export, back up and restore history without losing recovery state](https://github.com/moultonpoint/metten/issues/14)** — blocked by 8, 10, 11. Inspect storage use, export history, and create or restore a consistent secret-free workspace backup.
15. **[Finish the branded setup and authoring walkthrough](https://github.com/moultonpoint/metten/issues/15)** — blocked by 3, 4, 6, 11, 14, 91. Use the approved Metten identity through welcome, source setup, strategy import, Now, History and settings, with complete user and agent guides.
16. **[Measure engine responsiveness and enforce supported capacity](https://github.com/moultonpoint/metten/issues/16)** — blocked by 12, 13, 14. Publish measured limits and keep the engine truthful and responsive under supported Mac load.
17. **[Verify security and failure recovery independently](https://github.com/moultonpoint/metten/issues/17)** — blocked by 12, 13, 14, 15. Produce an evidence-backed review of malformed input, credential boundaries and purchase recovery before distribution.
18. **[Install and update a signed Mac release candidate](https://github.com/moultonpoint/metten/issues/18)** — blocked by 1, 15, 16, 17. Install the release candidate on a clean supported Mac and update it while preserving local state safely.
19. **[Perform separately authorized live acceptance and record release evidence](https://github.com/moultonpoint/metten/issues/19)** — blocked by 18, 91. Demonstrate the specified clean-setup to paper qualification to live purchase to settlement path under exact owner authorization.
20. **[Run a saved strategy in paper mode on observed Kalshi market data until stopped](https://github.com/moultonpoint/metten/issues/91)** — blocked by 5, 6, 9, 10, 11. Owner-approved addition, 30 November 2026, taken before 13 and 15. Run a saved strategy version on real market data at real time across successive markets, settling from actual results so the run can qualify the version.
