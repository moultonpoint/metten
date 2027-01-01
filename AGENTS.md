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

## Problems outside your scope

This applies to every agent: workers, reviewers, loops and subagents. A problem is something wrong or risky, not a style wish or an idea.

**Issues here are public.** Never put secrets, account data or private runtime records (including log lines and recordings from a real run) in an issue, comment, pull request or security report; describe them in your own words. If a problem is, or might be, a security weakness, do not write about it in an issue, comment, review or pull request: report it privately as [SECURITY.md](SECURITY.md) says, and tell the loop leader privately. If you cannot use the private form, give it privately to whoever gave you the task.

**If it may endanger money, saved data or the running bot now, raise the alarm first**, then file. Tell the loop leader, or else whoever gave you the task (agent or person). Do not touch the bot without authority.

When you find a problem that is not part of your task:

1. **Create a GitHub issue immediately.** Do not wait until your task is done, and do not leave it only in a chat, note, review or PR text. Search first; if an issue already covers it, add what is new there as a comment. If you may not or cannot create issues, give the full text to whoever gave you the task.
2. **Put in as much detail as you can:** what is wrong, where (file, line, commit), how to reproduce it, the evidence, the effect on trades, saved data or uptime, how often it happens, whether the running bot has it (if already known; do not probe the bot to find out), and a possible fix. Say what you proved and what you only suspect. Follow the [issue tracker workflow](docs/agents/issue-tracker.md).
3. **Tell the loop leader** (the "lead" in the issue tracker workflow) right away: the issue number, one line on what it is, and how serious it is. If you cannot message the loop leader, tell whoever gave you the task (agent or person); an agent passes it on at once.
4. **Go on with your own task.** Do not fix the problem or widen your change. Stop only if it is an absolute blocker: your task cannot be finished correctly or safely until the problem is fixed. Then say so to the loop leader.

In a review, faults the PR causes or worsens belong in the review; faults already on main get an issue. Possible security weaknesses stay private in both cases.

## References

- [Code map](docs/agents/code-map.md)
- [Implementation plan](docs/implementation-plan.md)
- [ADR 0003: Linux container runtime](docs/adr/0003-linux-container-runtime.md)
- [Maintainability standard](docs/agents/maintainability.md)
- [Issue tracker workflow](docs/agents/issue-tracker.md)
- [Triage labels](docs/agents/triage-labels.md)
- [Strategy format reference](docs/strategies/reference.md)
