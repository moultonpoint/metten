# Documentation map

- [ADR 0003: Linux container runtime](adr/0003-linux-container-runtime.md) — accepted container architecture (supersedes [ADR 0001](adr/0001-rust-engine-and-tauri-boundaries.md))
- [ADR 0002: MIT license](adr/0002-mit-license.md)
- [Implementation plan](implementation-plan.md) — active container-first roadmap indexed to GitHub issues
- [Agent code map](agents/code-map.md) — workspace layout and change entry points
- [Strategy loop](agents/strategy-loop.md) — propose, replay and holdout-grade strategy JSON
- [Maintainability standard](agents/maintainability.md), [Issue tracker workflow](agents/issue-tracker.md), [Triage labels](agents/triage-labels.md), [Domain conventions](agents/domain.md)
- [Strategy guides](strategies/README.md) — human authoring, agent authoring, field reference (`metten_rules_2`), and paper execution guide
- [Replay](strategies/replay.md) — `metten replay`, its options, and the fields and units of its market rows
- [Sources policy](sources/README.md) — observed provider source contracts
- [Product specification](../METTEN_DESIGN_DRAFT_2026-11-12.md) — core financial and engine invariants (with container pivot status)

Historical macOS verification logs, EGM drift reports, and multi-round proposal files were retired from `HEAD` on 25 December 2026 (#113) and remain preserved in Git history (`origin/main` at `e1f8c61`).
