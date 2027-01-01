<h1>
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/brand/exports/svg/metten-a-lockup-reversed.svg">
  <img src="assets/brand/exports/svg/metten-a-lockup-primary.svg" alt="Metten: three offset rounded pieces with a cobalt center, beside the lowercase metten wordmark" width="256">
</picture>
</h1>

Metten is an open-source, container-first Rust trading engine for running validated JSON strategies on Kalshi markets. Strategy rules stay cleanly separated from market-data feeds, order execution, accounting, and crash recovery.

> [!NOTE]
> **Early development:** Metten runs validated JSON strategies in observed paper mode (single-strategy `paper-run` or parallel multi-strategy `arena` off one shared live Kalshi/BRTI/Coinbase/Kraken feed), records rolling observed tick streams (`--record`), replays strategies deterministically (`replay` CLI and one-click dashboard replay), and serves a live Strategy Arena HTTP API & web dashboard (`--dashboard` / `dashboard`). **Live real-money trading is not wired yet:** `providers/kalshi_orders.rs` now encodes Kalshi's V2 single-book `bid`/`ask` IOC order contract, treats HTTP 400 as a hard refusal, and never reports any HTTP error as a zero fill. It has only been tested against local mock servers, is not connected to the CLI or runtime, and still needs security verification (#17) and separately owner-authorized demo/live verification (#19). Paper, replay, and local fixture results never prove live fills or profitability.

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

Stop cleanly after the current 15-minute market with `docker compose stop` (`SIGTERM`), from the web dashboard (`http://127.0.0.1:8080`), or by touching `/data/stop-after-market`.

The dashboard's **Market Journal** shows each strategy's current run beside its all-time record, and lists every run with its strategy version, newest first; **Markets** opens one run's markets. Every restart starts a new run from the starting balance, so results are added up over all runs but balances never are. All-time figures are sums of the same records `metten export` returns.

**Pause All** in the dashboard stops purchases in every arena strategy until **Resume**, even if the container is stopped, killed or restarted: an arena that starts paused says so in its log and on the dashboard. A paused strategy with `exits` can still sell what it holds. The pause is the file `/data/arena-paused`. To resume without the dashboard, run `docker compose stop`, `docker compose run --rm --entrypoint rm metten /data/arena-paused`, then `docker compose start`. Stopping does not lift a pause. If the dashboard says a pause could not be saved, a restart may lift it. `paper-run` has no Pause All and ignores the file.

Run the standalone Strategy Arena web dashboard & JSON validator with zero credentials:

```sh
docker run --rm -p 127.0.0.1:8080:8080 metten:local dashboard --bind 0.0.0.0:8080
# Open http://127.0.0.1:8080
```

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

# Parallel Strategy Arena with rolling observed tick capture:
METTEN_WORKSPACE=./data \
KALSHI_KEY_ID="your-kalshi-key-id" \
KALSHI_PRIVATE_KEY_PATH=./secrets/kalshi.pem \
cargo run --release --locked -p metten -- arena --record examples examples/paper-settings.example.json

# Deterministically replay one strategy or a folder of strategies over recorded ticks:
cargo run --release --locked -p metten -- replay examples examples/paper-settings.example.json ./data/recordings
```

## Back up, restore and export

These commands read `METTEN_WORKSPACE` and print JSON. `storage`, `export` and `backup` only read, so they are safe while Metten is running: at most, one of its saves waits a moment for the reader; `restore` refuses until it is stopped:

```sh
docker compose exec metten metten storage                       # database, WAL, recording, backup and free bytes
docker compose exec -T metten metten export > history.json      # secret-free history; --strategy <slug> for one
docker compose exec metten metten backup --keep 5               # writes /data/backups/backup-<utc_ms>-<seq>

docker compose stop
docker compose run --rm metten restore /data/backups/backup-<utc_ms>-<seq>
```

A restore checks the whole backup before changing anything and keeps the databases it replaced in `/data/replaced` (delete them yourself once you are sure). It starts nothing: restored runs are stopped, unresolved purchases still block new runs, and live trading in a restored workspace is refused, because orders sent after the backup are not in it. A restore leaves the workspace's arena pause as it was, and a backup does not carry one: an arena restored into a new workspace starts unpaused. Backups on the same volume do not protect against losing that volume; copy them elsewhere.

## Architecture

See [ADR 0003](docs/adr/0003-linux-container-runtime.md) and the [code map](docs/agents/code-map.md):

- [`crates/engine/`](crates/engine/) — pure Rust strategy parser/evaluator (`metten_rules_2`), fixed-point accounting (`10^-8 USD`), daily risk limits, SQLite WAL persistence, and duplicate-order recovery. Zero network or OS-specific dependencies.
- [`crates/runtime/`](crates/runtime/) — portable Tokio market-data adapters (Kalshi WS/REST, BRTI, Coinbase, Kraken), mounted-file/environment credential loader, and observed/controlled paper driver.
- [`crates/metten/`](crates/metten/) — Linux container CLI daemon (`paper-run`, `arena`, `dashboard`, `replay`, `validate`, `check`, `storage`, `export`, `backup`, `restore`) with graceful `SIGTERM`/`SIGINT` shutdown.
- [`Dockerfile`](Dockerfile) & [`docker-compose.yml`](docker-compose.yml) — multi-stage non-root Linux container packaging.
- [`examples/`](examples/) — learning strategy JSON and paper settings template.
- [`docs/`](docs/README.md) — ADRs, implementation plan, and strategy authoring guides.

## Security & credentials

- Secrets are supplied at runtime via read-only mounted files (`KALSHI_PRIVATE_KEY_PATH`, default `/run/secrets/kalshi.pem`) and `KALSHI_KEY_ID` — never committed to Git, stored in SQLite, or written to logs.
- Paper is the default. Live trading requires separate implementation (#12), security verification (#17), and explicit owner authorization (#19).
- To report a vulnerability privately, see [SECURITY.md](SECURITY.md).

## License

Licensed under the [MIT License](LICENSE). Brand artwork and font provenance are documented in [assets/brand/README.md](assets/brand/README.md).
