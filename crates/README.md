# Rust workspace crates

The workspace (`Cargo.toml`) consists of three portable Rust crates with zero macOS or desktop framework dependencies:

| Crate | Purpose |
| --- | --- |
| [`crates/engine`](./engine/README.md) (`metten-engine`) | Pure Rust strategy grammar/evaluator (`metten_rules_2`), fixed-point money math, daily risk limits, SQLite WAL durability, and duplicate-order recovery. |
| `crates/runtime` (`metten-runtime`) | Portable Tokio provider adapters (Kalshi WS/REST, BRTI, Coinbase, Kraken), mounted-file/environment credential loader, and observed/controlled paper driver. |
| `crates/metten` (`metten`) | Linux container CLI daemon (`paper-run`, `validate`, `check`) with graceful `SIGTERM`/`SIGINT` shutdown. |

Run workspace checks:

```sh
cargo fmt --all --check
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
```
