# Working on Impartus

Read [CONTRIBUTING.md](CONTRIBUTING.md), [REVIEW.md](REVIEW.md) and the
[review checklist](docs/review-checklist.md). Keep domain behavior in
`crates/impartus-core`, command parsing in `crates/impartus-cli` and desktop
code in `gui/impartus-gui`. Keep Rune patches out of the root dependency graph.

- Root: `make lint test` covers default and server features. Use `--locked`.
- Shared core or GUI: also run `make lint-gui test-gui` with the GUI lockfile.
- Docs, config or automation: `make policy` requires Python 3.11+ and PyYAML.
- Dependencies: `make security-deny` with cargo-deny installed, then run
  `cargo machete` in both the root and GUI workspaces.
- CLI changes: `cargo test --locked -p impartus-cli --test worker` exercises
  the subprocess boundary on Unix. Keep `--json` and `--events` separate and
  free of progress output. See [operations](docs/operations.md) and the
  [event contract](docs/cli-events.md) before changing output.

Use private temporary state and loopback fixtures. Never log credentials,
signed URLs, token caches or real lecture data. Use the core process helper
for child processes. Preserve no-follow file checks, the media origin policy,
loopback-only serving and the Host/Origin checks. Do not enable remote binds.
Update [OpenAPI](docs/openapi.yaml) with changes to the optional server.
Do not publish a release or deploy a worker as part of testing.
