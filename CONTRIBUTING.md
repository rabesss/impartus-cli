# Contributing

Thanks for helping improve `impartus-cli`.

## Local setup

```sh
make build        # debug build of the impartus CLI
make lint test    # fmt, clippy and tests for the CLI and core
make lint-gui test-gui   # the same for the GUI workspace
make policy       # repository policy tests (Python 3 with PyYAML)
make security     # gitleaks, cargo-audit, cargo-deny and trivy, when installed
```

## PR guidelines

- Keep PRs small and focused.
- Run `make lint test` before opening a PR (and the GUI targets for GUI changes).
- Update README/docs when changing commands, flags, JSON output, API routes, or config fields.
- Keep deterministic `--json` output stable for automation and agent workflows.
- Do not commit account details, local configs, generated job state, downloaded media, or private logs.
- Prefer tests with local fixtures and mocked upstream responses.
- A fix for a class of bug comes with a guard (a test, lint or CI check) so it cannot return.

## Bumping Rust

`RUST_TOOLCHAIN` in `.github/workflows/ci.yml` is the pinned toolchain. The
release workflow and the Dockerfile's `rust:<version>-bookworm` build image must
match it; `tests/policy` fails if they differ. Bump all three, plus the image
digest, in one PR. Dependabot ignores the `rust` image for this reason.

## Code style

- `cargo fmt` formatting and a clean `cargo clippy -- -D warnings`.
- Keep functions small and testable.
- Validate user-controlled paths and config values.
- Return actionable errors without exposing tokens, URLs with credentials, or private local state.

## Security-sensitive changes

Auth, the media origin policy, the local API server, path handling, ffmpeg and
mpv invocation, and retry/rate-limit behavior need extra review. See
[`docs/review-checklist.md`](docs/review-checklist.md) for the review rubric.
