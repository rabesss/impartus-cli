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
- Run `make lint test` for the root workspace. For GUI or shared-core changes,
  also run `make lint-gui test-gui`.
- Run `make policy` when changing docs, workflow or repository policy.
- Update README/docs when changing commands, flags, JSON output, API routes, or config fields.
- Keep deterministic `--json` output stable for automation and agent workflows.
- Do not commit account details, local configs, local library or watch state, downloaded media, or private logs.
- Prefer tests with local fixtures and mocked upstream responses.
- A fix for a class of bug comes with a guard (a test, lint or CI check) so it cannot return.

## Bumping Rust

`RUST_TOOLCHAIN` in `.github/workflows/ci.yml` is the pinned toolchain. The
release and security workflows, the Dockerfile's `rust:<version>-bookworm`
build image and the README must match it; `tests/policy` fails if they differ.
Bump them, plus the image digest, in one PR. Dependabot ignores the `rust`
image for this reason.

## Code style

- `cargo fmt` formatting and a clean `cargo clippy -- -D warnings`.
- Keep functions small and testable.
- Validate user-controlled paths and config values.
- Return actionable errors without exposing tokens, URLs with credentials, or private local state.

## Security-sensitive changes

Auth, the media origin policy, the loopback API server, path handling, ffmpeg
and mpv invocation, and retry/rate-limit behavior need extra review. See
[SECURITY.md](SECURITY.md) and the
[review checklist](docs/review-checklist.md).
