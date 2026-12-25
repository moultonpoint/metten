---
status: accepted
supersedes: 0001-rust-engine-and-tauri-boundaries
---

# Pivot Metten from a macOS Tauri desktop app to a Linux container runtime

Connor approved pivoting Metten from a macOS desktop application to a Linux container daemon on 25 December 2026 (#113).

## Context

Metten's core job is unattended 24/7 execution across 96 BTC 15-minute markets per day. Packaging it as a macOS Tauri app fought that goal at every turn:

- macOS Keychain locked API credentials whenever the screen locked (blocking unattended restarts and post-maintenance recovery in #99 Step 7).
- macOS App Nap, lid-close sleep, watchdog resets, and shared-laptop SSD contention degraded real-time feed ingestion.
- Apple signing identities, entitlements, provisioning profiles, and notarization (#18) added heavy release ceremony without improving strategy quality or execution safety.
- Meanwhile, the GUI was already frozen in favor of a headless CLI (`--paper-run`), and 99%+ of the Rust codebase (`crates/engine` and `providers/`) had no macOS requirement beyond `#[cfg(target_os = "macos")]` gating and a handful of Tauri glue lines.

## Decision

- Replace `src-tauri/` and the frozen desktop frontend with portable Linux-native workspace crates:
  - `crates/engine` (`metten-engine`): pure Rust strategy validation, deterministic evaluation, fixed-point accounting, risk limits, SQLite persistence, and recovery.
  - `crates/runtime` (`metten-runtime`): portable Tokio market-data adapters (Kalshi, BRTI, Coinbase, Kraken), mounted-file/environment credential loading, and observed/controlled paper execution.
  - `crates/metten` (`metten`): headless Linux CLI daemon with graceful `SIGTERM`/`SIGINT` shutdown (`paper-run`, `validate`, `check`).
- Package and deploy Metten as a non-root multi-stage Linux Docker container (`Dockerfile` + `docker-compose.yml`) with `/data` persistent SQLite storage, `/strategies` JSON strategy files, and read-only mounted Kalshi private key secrets (`/run/secrets/kalshi.pem` + `KALSHI_KEY_ID`).
- Replace the desktop GUI with an optional container-served HTTP API and web dashboard (#115) when parallel paper runs (#13) are ready.
- Retire EGM drift reports, multi-round proposal essays, and standalone verification novels (historical records remain in Git history). PR descriptions, focused behavior tests, and observed run metrics are the record.

## Preserved invariants

- Supported strategy changes stay in validated JSON (`metten_rules_2`); adapters never branch on strategy names.
- Exact fixed-point money math, write-ahead SQLite intent durability, duplicate-order fencing, feed-loss fencing, and UTC daily risk limits remain owned by `crates/engine`.
- Secrets never enter source, logs, SQLite, strategy JSON, exports, or API responses.
- Paper outcomes never prove live acceptance or fills. Real-money orders, live accounts, and paid deployments always require explicit separate owner authorization.
