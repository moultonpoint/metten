# Contributing to Metten

Metten is an open-source, container-first Rust trading engine for Kalshi strategies. Read the [README](README.md) for quickstart commands, [ADR 0003](docs/adr/0003-linux-container-runtime.md) for the container architecture, and [docs/implementation-plan.md](docs/implementation-plan.md) for the active roadmap.

## Find work

Check [open issues](https://github.com/moultonpoint/metten/issues) and their blockers before starting. Keep changes bounded to one issue and follow the [maintainability standard](docs/agents/maintainability.md).

## Set up and check changes

Requires Rust `1.100.0` (pinned in `rust-toolchain.toml`), Python 3, Node.js 24, OpenSSL 3 or later as `openssl` on the PATH (macOS ships LibreSSL, which the signing test cannot use), and Docker (for container image verification).

Run checks locally before opening a PR:

```sh
cargo fmt --all --check
cargo test --workspace --locked
cargo test -p metten-engine --release --locked --test strategy -- --ignored --nocapture
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo build --release --locked -p metten
python3 scripts/verify-paper.py target/release/metten
python3 tests/check-staged.test.py
python3 tests/paper-runner.test.py
node --test tests/examples.test.mjs
docker build -t metten:local .
docker run --rm metten:local validate /examples/learning.json
docker run --rm metten:local check
```

Describe what you changed, link the issue, and report checks and remaining limitations in the PR description. Never present paper or replay results as proof of live fills.

## Protect credentials and money

- Use controlled inputs and test fixtures. Never commit real credentials, private keys, account data, or private runtime logs.
- No issue or contribution authorizes real credentials, live accounts, paid services, or real-money orders without explicit owner authorization.
- Report security vulnerabilities privately via [SECURITY.md](SECURITY.md).

## Security scanning & action pins

- External GitHub Actions in `.github/workflows/` are pinned to full commit SHAs with readable version comments.
- `.github/workflows/codeql.yml` scans Rust, JavaScript/TypeScript, GitHub Actions, and Python on `ubuntu-latest`.
- `.github/dependabot.yml` tracks Cargo, Docker, and GitHub Actions updates weekly; merges remain manual after passing CI.
