# Review Checklist

This is the enforced review rubric for `impartus-cli`. Every PR must be checked
against it. It replaces the previously committed (now gitignored) bot-specific
configs with a single, enforceable, in-repo contract. Bot-specific YAML may stay
local, but **policy lives in git**.

Reviewers should block a PR that fails any **BLOCKER** item. **SHOULD** items are
strongly recommended; raise them but do not block on minor cases.

---

## Security (all BLOCKER)

- **No secrets in logs or errors.** Upstream URLs may carry auth tokens in the
  query string (e.g. `fetchvideo?...&token=...`). Any error that can reach a log
  (`tracing`/`eprintln!`, `format!` around a raw URL, handler failure responses)
  must go through `impartus_core::secrets` (`redact_token`, `displayable_origin`).
  `reqwest::Error` embeds the request URL; strip it with `without_url()` before
  it can reach an error message.
- **Credential-adjacent files are owner-only.** Token caches, local playlists,
  the library and logs are created `0600` (directories `0700`) without
  following symlinks.
- **Untrusted paths are validated.** Output names derived from upstream data
  cannot traverse (`..`) or escape the output directory.
- **The server stays on loopback.** `impartus serve` binds 127.0.0.1 only and
  ignores `listenAddr` and `allowRemoteAccess`. It rejects requests whose
  `Host` or `Origin` is not loopback.
- **Unauthenticated endpoints reveal nothing useful.** `/api/v1/health` returns
  only status and version, never which credentials are set.
- **Subprocesses get argv arrays and no credentials.** ffmpeg and mpv are run
  with `tokio::process::Command` and discrete args, never a shell, with
  `IMPARTUS_USERNAME`/`IMPARTUS_PASSWORD` removed from their environment, and
  are killed when dropped.
- **Media origin policy holds.** The session token is never sent to an origin
  outside `baseUrl` and `mediaOrigins`, and response bodies are read against a
  size cap. `tests/media_fetch.rs` must keep covering any change here.

## Architecture (SHOULD)

- **Domain logic lives in `impartus-core`.** The CLI and GUI stay thin; do not
  reimplement download, selection or library logic in a front end.
- **Defaults honor explicit config.** Fields whose zero value is meaningful
  (e.g. `enableJitter`) keep an explicit value through `apply_defaults()`.
- **Split large files by concern.** `tests/policy` caps production Rust code
  (lines before the `#[cfg(test)]` module); new behavior goes in focused
  modules rather than raising the cap.

## Testing (SHOULD)

- `make lint test` passes on every PR, plus `make lint-gui test-gui` for GUI
  changes and `make policy` for workflow, Dockerfile or release changes.
- New security-relevant code ships with a regression test that fails if the
  protection regresses (e.g. a token-leak assertion).
- Tests use local fixtures and mocked upstreams; no network in unit tests.

## Config field checklist

`Config` uses `#[serde(rename_all = "camelCase")]`. A new operator-facing field
must appear in `sample.config.json` and the README configuration table, and a
new `IMPARTUS_*` override in the README environment table.

When adding or changing a config field, still review the judgment calls that
tests cannot infer automatically: defaulting semantics (does an explicit zero
value survive `apply_defaults()`?) and validation bounds in `validate()`.

## Complexity budget

- Aim for fewer than 500 production lines per file. Split new work before
  it exceeds 1,000. The separate CI ceiling for existing files is
  [`MAX_PRODUCTION_RUST_LINES`](../tests/policy/test_hygiene.py).
- Test files: split by concern; avoid single files > 1000 lines.
- Functions: small and single-purpose; prefer extraction over duplication.
