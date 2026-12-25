# Metten container-first implementation plan

Metten pivoted from a macOS Tauri desktop app to a Linux container daemon on 25 December 2026 ([ADR 0003](adr/0003-linux-container-runtime.md)). GitHub issues own acceptance criteria and status; this document is a concise sequence index.

Live account access, real-money orders, and paid deployments always require separate explicit owner authorization. Paper and replay results never prove live acceptance or fills.

## Active sequence

### Phase 1 — Container foundation
- **[#113 Container pivot: extract portable Linux runtime, Dockerfile, mounted credentials and resilient lifecycle decoding](https://github.com/moultonpoint/metten/issues/113)** — blocked by None. Extract `crates/runtime` + `crates/metten`, add Linux Docker packaging & mounted-file credentials, fix unknown informational lifecycle handling and unbounded trade retention, and run the 24-hour unattended container soak.

### Phase 2 — Strategy Arena (fast, fun iteration)
- **[#13 Strategy Arena: run multiple independent paper strategies in parallel on one shared live feed](https://github.com/moultonpoint/metten/issues/13)** — blocked by #113.
- **[#114 Observed tick recorder and fast deterministic strategy replay](https://github.com/moultonpoint/metten/issues/114)** — blocked by #113.
- **[#115 Container HTTP API and live Strategy Arena web dashboard](https://github.com/moultonpoint/metten/issues/115)** — blocked by #113, #13.

### Phase 3 — Live execution & profitability unlocks
- **[#12 Execute and reconcile live Kalshi IOC requests through the container engine](https://github.com/moultonpoint/metten/issues/12)** — blocked by #113.
- **[#116 Profitability unlock: resting maker limit orders and cancel/replace lifecycle](https://github.com/moultonpoint/metten/issues/116)** — blocked by #12.
- **[#117 Profitability unlock: early exits (take-profit, stop-loss and rule-based exit)](https://github.com/moultonpoint/metten/issues/117)** — blocked by #12.
- **[#118 Profitability unlock: multi-series expansion beyond BTC 15m (ETH 15m, SOL 15m, hourly)](https://github.com/moultonpoint/metten/issues/118)** — blocked by #113, #13.

### Phase 4 — Hardening, backup & live acceptance
- **[#17 Verify container security and failure recovery independently](https://github.com/moultonpoint/metten/issues/17)** — blocked by #113, #12, #13, #14.
- **[#14 Export, back up and restore container SQLite history without losing recovery state](https://github.com/moultonpoint/metten/issues/14)** — blocked by #113.
- **[#19 Perform separately authorized live container acceptance and record evidence](https://github.com/moultonpoint/metten/issues/19)** — blocked by #12, #17.

## Completed & retired history

- **Completed foundation:** #1 (MIT license), #2–#11, #28–#31, #91 (observed paper feeds), and steps 1–5 of #99 (#98, #100–#110).
- **Retired on container pivot (`wontfix`):** #15 (Mac Tauri walkthrough → #115), #16 (Mac renderer capacity campaign), #18 (signed Mac `.app` release candidate), #26 (EGM drift baseline), and #99 (Mac Keychain headless soak → #113).
