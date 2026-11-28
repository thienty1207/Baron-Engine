# Codex Security Audit Enablement

**Date:** 2026-11-28
**Base:** `origin/main` at `e25571301c7ce4a5a892e0ed51738b27eef4c9aa` (stable source v5.0.2)

## Goal

Make the existing Baron security-audit workflow usable from Codex for confirmed, in-scope fixes while preserving the separate sandbox gate for running target code and closing remediation.

## Findings

- The Codex adapter installs the Baron Core security-audit asset and exposes the three quality-agent projections.
- Prepare selects the security-audit plan for meaningful application changes.
- Prepare currently sets `remediation_policy.auto_fix_authorized` to false unconditionally.
- The skill also says not to edit target source while the sandbox is unverified, which conflates source mutation with executing target-controlled code.
- SPEC-08 remains open: representative-project E2E acceptance and a trusted OS sandbox have not been verified. No 100% or clean-audit claim is justified.

## Design

1. Core may authorize a narrow source edit only when the current request has change authority and Prepare has no blocking issues. Read-only, ambiguous, intent-blocked, or control-plane-blocked requests remain non-mutating.
2. Source-edit authority is separate from target execution, regression execution, independent gate evidence, proof, trace, and finding closure. Without an enforced sandbox, these remain not run or blocked and remediation stays incomplete.
3. Codex instructions must load the canonical route-selected skill and obey both fields independently.
4. Correct stale skill statements about SPEC-08-04 and the release state.
5. Pause new Claude, VS Code, and OpenCode adapter work. Keep already released Codex/Claude behavior intact; do not publish pending adapter changes.

## Implementation and verification

- Add failing prepare/adapter contract tests first.
- Update Rust Prepare policy, Codex guidance, and the canonical security-audit skill.
- Run the focused Core, adapter, CLI security-audit and prepare suites, then required format, workspace tests, and warnings-denied Clippy.
- Report Codex automation/readiness separately from real Codex Desktop acceptance and sandbox-backed remediation. Do not claim 100% until both are verified.

### Local implementation result

- Implemented the policy split in Rust Prepare: narrow source edits are
  authorized only when `authority.mutation_allowed` is true and Prepare has no
  blockers. Read-only and intent-blocked cases remain false.
- Updated the generated Codex `AGENTS.md` contract and canonical skill to
  require an independently confirmed in-scope finding before editing, while
  keeping target execution and finding closure separate.
- Added regressions for change authority, read-only authority, confirmation
  blockers, and the generated Codex projection.
- Passed `cargo fmt --all -- --check`,
  `cargo test --workspace --all-targets --no-fail-fast -j 2`,
  `cargo clippy --workspace --all-targets -- -D warnings`, and focused Codex
  and security-audit suites.
- Still open: real Codex Desktop acceptance, representative-project E2E, and
  trusted OS sandbox verification. No 100% claim, commit, push, or release.

## Persisted-state boundary

Only this clean source worktree, the plan, maintained Baron status/build notes, and tests/source in this branch may change. Preserve the existing dirty SPEC-06/OpenCode worktree and all user project/Vault data. No release, install, external project mutation, or push until acceptance evidence is reviewed.
