# REVIEW.md

## Review Contract
- Review only issues introduced by the current pull request unless a changed line exposes an existing critical risk.
- Prioritize correctness, security, data integrity, auth, destructive operations, and user-visible regressions.
- Keep comments actionable: name the failing behavior, the affected path, and the smallest credible fix.
- Do not flag formatting-only issues, dependency freshness, or broad refactors when existing tooling or maintainers already own them.

## Severity Calibration
- Critical: data loss, privilege escalation, token or secret exposure, billing mistakes, broken authentication, destructive operations without safeguards.
- Warning: missing validation, unsafe defaults, untested edge cases, concurrency/race risks, resource leaks, misleading errors.
- Nit: avoid unless the issue materially affects maintainability or repeated review history says this repo needs attention there.

## Verification Expectations
- Business logic changes need tests that assert observable behavior.
- Security-sensitive changes need negative tests or clear manual verification notes.
- For changes to the shared Rust core, check both the CLI and the Rune GUI.
- Preserve CLI and loopback API compatibility unless the PR documents a breaking change.
- Apply the [review checklist](docs/review-checklist.md) to every PR.
- Generated files, snapshots, and lockfiles should only be reviewed when they are the actual source of risk.

## Agent-Maintained Review Memory
Agents that open or update PRs in this repository must keep this section current when review history shows a repeated pattern. Add dated bullets only for durable repo-specific lessons, not one-off PR commentary.

- 2026-08-14: Pullfrog uses the organization-level Custom OAI connection with
  `glm-5.3`. Keep its endpoint and credentials in the Pullfrog console; do
  not add a Pullfrog OpenCode config or a repo-root `opencode.json`.
- 2026-08-21: Windows credential files need a handle-based no-follow open and
  a protected owner-private DACL before secret bytes are written. POSIX mode
  arguments, `Chmod(0600)`, and a preceding `Lstat` do not prove those Windows
  guarantees; require native tests for the platform-specific implementation.
- 2026-12-20: The Rust port does not persist the token cache on Windows. Do not
  add a Windows cache write without an owner-only protected DACL and native
  tests, matching the 2026-08-21 rule above.
