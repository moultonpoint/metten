# Code loop

One pass finds and fixes one real weakness in Metten, proves it with a test, and opens one pull request. A pass that finds nothing worth fixing says so and changes nothing.

## 1. Pick one target

Start from fresh `origin/main`. Read the open pull requests and issues and skip anything another task is changing. If the previous loop pull request is still open, finish that one instead of starting another.

Pick the single highest-impact item from one of these:

- a bounded bug, above all a control or safety limit that reports success without taking effect
- a missing fault-injection test (kill, full disk, lost reply, feed loss)
- a crash or restart recovery gap
- a measured performance regression
- an unchecked [issue #17](https://github.com/moultonpoint/metten/issues/17) security item

Confirm it in the code and write a test that fails on `main` before fixing it. If the existing code already passes, keep the test only when it covers a real gap.

## 2. Stay in scope

- Change only what the target needs: its root cause, callers, tests and the document that owns the contract.
- Keep `crates/engine` free of network and UI code. Never branch on strategy names.
- New features, dependency bumps, refactors and format or schema changes are separate work.

## 3. Pass the gate

```sh
scripts/code-loop-gate.sh
```

It runs formatting, Clippy with warnings denied, every `cargo test --workspace` test, the Node and Python script tests, then builds the container and runs its offline self-check. CI also runs the release build with `scripts/verify-paper.py`, the full-hour history test and two more container smoke commands. `--no-docker` skips only the container; say so in the pull request, and CI must pass it.

A failing check is a finding. Never skip or loosen a test, or retry it until it passes. Some tests assert wall-clock timing and fail while other builds load the machine: show that the same test passes and fails alike on `main` under that load, rerun the gate once the machine is quiet, and report both results.

## 4. Stop

- Open at most one pull request per pass, and never push to `main`.
- Run the adversarial review in [AGENTS.md](../../AGENTS.md) before handing over. Do not merge: that also needs green CI.
- Never use live credentials, account access, real-money endpoints or a paid service.
- Never put secrets or private run records in code, logs, issues or pull requests.
- Stop and ask the owner when a fix changes trading behavior beyond the defect, risks stored data, or cannot pass the gate.

The pull request description is the record: the defect, its effect, the test that failed first, the gate result, what the review found and left open, and the next best target.
