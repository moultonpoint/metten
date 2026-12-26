# Working on Metten

Metten is an open-source, container-first Rust trading engine and runtime for supported Kalshi strategies (see [ADR 0003](docs/adr/0003-linux-container-runtime.md)).

## Architecture & invariants

- **Strategy separation:** Supported strategy changes belong in validated JSON (`metten_rules_2`). Provider adapters and runtime code must never branch on strategy names.
- **Engine ownership:** `crates/engine` (`metten-engine`) owns strategy validation, deterministic evaluation, fixed-point accounting, risk limits, SQLite durability, and recovery with zero network or UI dependencies.
- **Portable runtime:** `crates/runtime` (`metten-runtime`) owns live provider adapters, mounted-file/environment credentials, and observed paper/live execution. `crates/metten` (`metten`) is the Linux CLI/daemon entrypoint packaged in Docker (`Dockerfile`, `docker-compose.yml`).
- **Testing & honesty:** Test behavior through public engine and runtime interfaces with controlled inputs. Never claim paper or replay outcomes prove live exchange acceptance or fills.
- **Credentials & real money:** No issue or label authorizes live credentials, account access, paid services, deployment, or real-money validation without explicit owner authority. Keep secrets and private runtime records out of source, logs, SQLite, issues, and exports.

## Lean engineering workflow

- Implement one bounded GitHub issue at a time; check its blockers and acceptance criteria first. See [docs/implementation-plan.md](docs/implementation-plan.md) and [docs/agents/code-map.md](docs/agents/code-map.md).
- Keep the repo free of bloat and paperwork theater: the pull request description and passing checks (`cargo fmt`, `cargo test`, `cargo clippy`, container build) are the record. Do not add EGM drift reports, multi-round proposal essays, or standalone verification logs.
- Before calling any change ready to merge, always have adversarial subagents that did not write it try to break the final diff. Fix what is real, have them re-check those fixes, and tell the owner what stays open. If no reviewer can run, the change is not ready: say so.
- Speak to the owner in plain English. Own routine engineering details; ask only about consequential scope, cost, or risk decisions.
- Preserve the root `README.md` as the GitHub project page (never create `.github/README.md`).

## References

- [Code map](docs/agents/code-map.md)
- [Implementation plan](docs/implementation-plan.md)
- [ADR 0003: Linux container runtime](docs/adr/0003-linux-container-runtime.md)
- [Maintainability standard](docs/agents/maintainability.md)
- [Issue tracker workflow](docs/agents/issue-tracker.md)
- [Triage labels](docs/agents/triage-labels.md)
- [Strategy format reference](docs/strategies/reference.md)
