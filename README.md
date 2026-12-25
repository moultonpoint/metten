<h1>
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/brand/exports/svg/metten-a-lockup-reversed.svg">
  <img src="assets/brand/exports/svg/metten-a-lockup-primary.svg" alt="Metten: three offset rounded pieces with a cobalt center, beside the lowercase metten wordmark" width="256">
</picture>
</h1>

Metten is an open-source, container-first Rust trading engine for running validated JSON strategies on Kalshi markets. Strategy rules stay cleanly separated from market-data feeds, order execution, accounting, and crash recovery.

> [!NOTE]
> **Early development:** Metten runs validated JSON strategies in observed paper mode (single-strategy `paper-run` or parallel multi-strategy `arena` off one shared live Kalshi/BRTI/Coinbase/Kraken feed) inside a Linux container. Tick replay (#114), the live web dashboard (#115), and live real-money order execution (#12) are next on the roadmap. Paper results never prove live fills or profitability.

[Write a strategy](docs/strategies/authoring.md) · [Agent authoring](docs/strategies/agent-authoring.md) · [Strategy reference](docs/strategies/reference.md) · [Roadmap](docs/implementation-plan.md) · [Issues](https://github.com/moultonpoint/metten/issues)

## Quick start (Docker)

Build the container and verify the engine with zero credentials:

```sh
docker build -t metten:local .
docker run --rm metten:local validate /examples/learning.json
docker run --rm metten:local check
```

Run a strategy in observed paper mode with Docker Compose (using your own Kalshi API key ID and read-only PEM secret file):

```sh
mkdir -p secrets
# Place your Kalshi RSA or Ed25519 PEM private key at ./secrets/kalshi.pem (chmod 0400)
KALSHI_KEY_ID="your-kalshi-key-id" docker compose up --build
```

Stop cleanly after the current 15-minute market with `docker compose stop` (`SIGTERM`) or by touching `/data/stop-after-market`.

## Quick start (local Rust)

Requires Rust `1.100.0` (pinned in `rust-toolchain.toml`):

```sh
cargo test --workspace --locked
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo run --locked -p metten -- validate examples/learning.json
cargo run --locked -p metten -- check
```

Run observed paper mode directly (single strategy or parallel Strategy Arena):

```sh
# Single strategy:
METTEN_WORKSPACE=./data \
KALSHI_KEY_ID="your-kalshi-key-id" \
KALSHI_PRIVATE_KEY_PATH=./secrets/kalshi.pem \
cargo run --release --locked -p metten -- paper-run examples/learning.json examples/paper-settings.example.json

# Parallel Strategy Arena (all strategy JSON files in a folder on ONE shared live feed):
METTEN_WORKSPACE=./data \
KALSHI_KEY_ID="your-kalshi-key-id" \
KALSHI_PRIVATE_KEY_PATH=./secrets/kalshi.pem \
cargo run --release --locked -p metten -- arena examples examples/paper-settings.example.json
```

## Architecture

See [ADR 0003](docs/adr/0003-linux-container-runtime.md) and the [code map](docs/agents/code-map.md):

- [`crates/engine/`](crates/engine/) — pure Rust strategy parser/evaluator (`metten_rules_2`), fixed-point accounting (`10^-8 USD`), daily risk limits, SQLite WAL persistence, and duplicate-order recovery. Zero network or OS-specific dependencies.
- [`crates/runtime/`](crates/runtime/) — portable Tokio market-data adapters (Kalshi WS/REST, BRTI, Coinbase, Kraken), mounted-file/environment credential loader, and observed/controlled paper driver.
- [`crates/metten/`](crates/metten/) — Linux container CLI daemon (`paper-run`, `validate`, `check`) with graceful `SIGTERM`/`SIGINT` shutdown.
- [`Dockerfile`](Dockerfile) & [`docker-compose.yml`](docker-compose.yml) — multi-stage non-root Linux container packaging.
- [`examples/`](examples/) — learning strategy JSON and paper settings template.
- [`docs/`](docs/README.md) — ADRs, implementation plan, and strategy authoring guides.

## Security & credentials

- Secrets are supplied at runtime via read-only mounted files (`KALSHI_PRIVATE_KEY_PATH`, default `/run/secrets/kalshi.pem`) and `KALSHI_KEY_ID` — never committed to Git, stored in SQLite, or written to logs.
- Paper is the default. Live trading requires separate implementation (#12), security verification (#17), and explicit owner authorization (#19).
- To report a vulnerability privately, see [SECURITY.md](SECURITY.md).

## License

Licensed under the [MIT License](LICENSE). Brand artwork and font provenance are documented in [assets/brand/README.md](assets/brand/README.md).
