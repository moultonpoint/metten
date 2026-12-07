# Working on Metten

Before substantive planning, implementation or review, follow [published-instruction discovery](docs/agents/verification.md#published-instruction-discovery), reading that procedure at the freshly resolved default-branch commit. This applies even when the selected worktree predates a published standard; preserve its approved task and unfinished work.

Read the product specification before implementation and ADR 0001 before changing the engine or desktop integration. The product specification is `METTEN_DESIGN_DRAFT_2026-11-12.md`; it is the source of truth for behavior. GitHub issues are the implementation tracker; the implementation plan links the approved sequence.

Implement one bounded issue at a time. Check its blockers and acceptance criteria before starting; `ready-for-agent` describes a prepared brief, not permission to bypass open blockers. Keep supported strategy changes in validated JSON. The shared Rust engine owns orders, limits, accounting and recovery; Tauri displays state and requests actions. Provider adapters must not branch on strategy names.

Use behavior tests through the engine's public interface with controlled inputs. Add focused packaged-app checks for credentials, storage and IPC. Reuse passing evidence for unchanged behavior; explain any missing required evidence. Never claim paper outcomes prove live acceptance or fills.

No issue or label authorizes real credentials, account access, paid services, deployment or real-money validation. Obtain exact owner authority for those actions. Do not operate another trading application or import its code or strategy thresholds. Keep secrets and private runtime records out of source, logs, issues and exports.

Speak to the owner in plain English. Own routine engineering details; ask only about consequential scope, cost or risk decisions. Keep this repository free of bloat: implement only approved requirements, reuse existing code and tools, and remove confirmed unused or duplicate code within the approved task. Add extra layers, dependencies or features only for a concrete current need. Preserve necessary safety checks, meaningful tests, evidence and unrelated work.

Preserve the root README as the GitHub project page. Do not create `.github/README.md`: GitHub displays it in preference to the root README. Document GitHub workflows in an existing guide or a differently named file.

## Paper first

Until [issue #99](https://github.com/moultonpoint/metten/issues/99) is closed, only work that serves #99 is in scope. Issues #12–#19 and #26 and dependency updates are parked. The window (UI) and real-money parts are frozen: not extended, not deleted. For this phase the pull request description is the only record: no verification records, drift reports or review-round logs.

## Agent skills

For features, bug fixes, refactors, tests, tooling and code reviews, follow [the maintainability standard](docs/agents/maintainability.md). Keep the route from a requested change to its owner, contract and meaningful check short; justify added structure through a current requirement.

For locating code or scoping a change, start with [the code map](docs/agents/code-map.md), then follow the relevant component contract and tests. Update the map when a change moves an entry point or adds a maintained boundary.

For evidence navigation, bounded source reads, coordinated delegation, session closeout and mixed-work checkpoint commits, follow [the verification guide](docs/agents/verification.md).

### Issue tracker

When opening, triaging, assigning, starting or closing issues, follow [the issue workflow](docs/agents/issue-tracker.md).

### Triage labels

Use the five standard triage labels. See `docs/agents/triage-labels.md`.

### Domain docs

Use one root glossary and `docs/adr/` for accepted decisions. See `docs/agents/domain.md`.
