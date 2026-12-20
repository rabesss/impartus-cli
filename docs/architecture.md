# Architecture

The CLI and the Rune GUI share a library but use separate Cargo workspaces.

```text
crates/impartus-core   domain library independent of both front ends
crates/impartus-cli    the `impartus` binary and the optional loopback server
gui/impartus-gui       native Rune desktop app (separate Cargo workspace)
```

The GUI depends on `impartus-core` by path. It lives in its own workspace
because Rune needs `[patch.crates-io]` git overrides for its windowing and
graphics crates; keeping them out of the root workspace keeps the CLI build
small and free of GUI dependencies.

## Core modules

| Module | Responsibility |
|--------|----------------|
| `config` | JSON config plus `IMPARTUS_*` overrides, defaults, validation, redacted views |
| `client` | Login, course and lecture APIs, playlist and key fetches, media origin policy, size caps, token cache |
| `secrets` | Token variants, redaction, and withholding the session token from unlisted media URLs |
| `models` | API and playlist types; `Debug` output never prints key or segment URLs |
| `crypto` | AES-128-CBC segment decryption with zeroized keys |
| `downloader` | Chunk download, resume, decryption, ffmpeg joins and audio extraction, atomic publication |
| `stream` | Loopback decrypting HLS proxy with a bounded single-flight segment cache |
| `player` | Supervised mpv over owner-private JSON IPC |
| `library` | SQLite (WAL) store of artifacts, files, resume state and watch jobs |
| `watch` | Durable polling cycles over configured targets |
| `events` | NDJSON lifecycle events (`--events`) |
| `doctor` | Local prerequisite and permission checks |
| `process` | Child process builder that strips the login variables from ffmpeg and mpv |
| `retry` | Jittered exponential backoff within `retryBudget` |
| `artifact`, `error`, `lockfile`, `selection` | Artifact identity, error types, the single-watcher lock, lecture selection |

## Media origin policy

Requests to `baseUrl` and the listed `mediaOrigins` carry the session token.
For any other origin the token is removed from the query (the rest of the
signed query is kept byte for byte) and the request is refused if the token
still appears anywhere in the URL. With `strictMediaOrigins` such requests are
refused before they are sent. Redirects are followed by hand: HTTPS to remote
HTTP downgrades, listed to unlisted, and unlisted to a different unlisted
origin are refused. Every response body is read against a fixed size cap.

## Platform support

Private library state, token caching, advisory locks, scratch workspaces and
player IPC are Unix-only. On other systems they fail closed (or, for the token
cache, keep the session in memory) instead of falling back to weaker
pathname-based behaviour. CI builds and tests the workspace on Windows to keep
those paths compiling and failing safely.

The root workspace declares Rust 1.89 as its floor. CI pins 1.98.1 for
formatting, lint, tests and release builds. The separate minimum-version job
runs the equivalent of `cargo +1.89.0 check --locked --workspace --all-features`.
The GUI uses the pinned toolchain, not the root workspace minimum.

## Releases

release-please keeps `version.txt`, the changelog and the `impartus-cli-v*`
tags. Release builds set `IMPARTUS_BUILD_VERSION` and `IMPARTUS_BUILD_DATE`,
which `impartus_core::VERSION` and `impartus version` report; local builds fall
back to `version.txt`. Cargo package versions are internal, not release tags.
The static Linux CLI and native glibc GUI ship separately. The Packages workflow builds, scans and smoke-tests
the multi-platform container image before publishing it to GHCR.
