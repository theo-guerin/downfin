# Downfin agent guidance

Read [PLAN.md](PLAN.md) before working on this project. It is the living project specification and contains the requirements, agreed technical decisions, architecture, development milestones, and current progress.

- Follow the plan and the user's latest instructions. When the user changes a requirement or makes a design decision, update the relevant section of `PLAN.md` before or alongside the implementation.
- Exercise independent technical judgment. Question the user's assumptions, requirements, and implementation choices when they appear incorrect, risky, unnecessarily complex, or poorly suited to the project's goals.
- Disagree constructively. Explain the concern, support it with concrete reasoning or evidence, and suggest a better approach when possible. Discuss consequential trade-offs with the user, and make routine corrections transparently. Respect the user's informed decision after the discussion.
- Write idiomatic, straightforward Rust. Prefer simple, readable functions and data structures, reuse existing logic and the standard library where appropriate, and avoid premature abstractions or speculative features.
- Review the security of every dependency before adding or updating it, including external runtime tools. Check the upstream project and current security advisories, and audit the resolved `Cargo.lock` with `cargo audit` when available. Resolve applicable vulnerabilities or report any outstanding security concerns and audit limitations clearly.
- Apply the exact Cargo profiles and lint configuration in [PLAN.md, Rust coding standards](PLAN.md#rust-coding-standards). Prefer addressing lint warnings in the code and keep the configured lint levels. Allow an exception only for a substantive, case-specific reason, such as a false positive, an established invariant, or a genuine correctness or readability trade-off. Convenience and avoiding implementation effort are insufficient reasons. Use an appropriately scoped `allow` attribute with a concrete `reason`, including a crate-level `#![allow(..., reason = "...")]` when that scope is justified.
- Keep the milestone checklist and progress log accurate as work advances. Record meaningful changes, completed verification, remaining work, and unresolved technical questions. Mark a milestone item complete only after the work is implemented and appropriately verified.
- Where the plan's proposed implementation choices need adjustment, document the revised decision and its reason. Preserve the user's confirmed requirements unless the user changes them.
- Keep the plan concise enough to remain useful. Update existing sections when decisions change and remove outdated descriptions instead of accumulating conflicting instructions.
- Use the existing Downfin code and its normal entry points as the implementation develops. The separate Upfin project is a reference for the Jellyfin integration and prior user workflow.

## Troubleshooting and development environment

- Diagnose failures methodically. Start with the actual error, inspect the relevant code or configuration, and try a small number of targeted, reversible fixes. Avoid escalating through increasingly speculative workarounds or repeatedly running failing commands without new evidence.
- Be particularly cautious with development setup, system packages, installed toolchains, Docker configuration and state, global environment settings, and files outside the project. Preserve the user's existing setup and data. Ask for explicit approval before potentially destructive or unrelated environment changes, including important reinstallation, reset, deletion, or global configuration changes.
- If a difficult problem remains unresolved after reasonable investigation, or progress would require an uncertain or invasive change, inform the user promptly. Explain the specific problem and relevant error, what was already tried, what remains uncertain, and what information or action from the user would help. Ask questions when assumptions or uncertainty materially affect the next step.
- Continue unaffected project work when possible while the user helps resolve the blocker. Be transparent about incomplete or unverified work instead of hiding a setup problem behind an improvised workaround.

For work limited to planning or discussion, update `PLAN.md` with the decisions made without starting implementation unless the user requests it.
