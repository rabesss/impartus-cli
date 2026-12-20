# Rust migration and worker operations

## Upgrading a local install

Stop any watcher before changing binaries. Keep a private copy of the previous
binary, configuration and complete state directory (including SQLite sidecars).
Check `impartus version --json` against the selected release. The Rust CLI is
noninteractive: start with `impartus --help` or use the separate desktop app.
Existing config files still load. Remove `slides`, `numWorkers`, `enablePipeline`,
`decryptWorkersPerLecture`, `listenAddr` and `allowRemoteAccess` and any matching
environment overrides together. For segment concurrency tune
`downloadWorkersPerLecture` instead. See [tuning](download-performance.md).

Run `impartus doctor` locally. Its report includes paths. A missing mpv is a
playback issue, not a download prerequisite. Test one selected lecture before
resuming a schedule. To roll back, stop writers, preserve the new state for
diagnosis and restore the prior binary with its matching private state copy.

## Headless worker

Run the CLI as a subprocess. No daemon, public port, GUI or mpv is needed. Use a CLI
release archive for the right OS and CPU, not the GUI archive. For a smaller
source build without the optional API:

```sh
cargo build --release --locked -p impartus-cli
```

Run as a non-root user with FFmpeg, CA certificates and a private working
directory. Inject `IMPARTUS_USERNAME`, `IMPARTUS_PASSWORD` and `IMPARTUS_BASE_URL`
from the service's secret store, not command arguments. Keep `XDG_CONFIG_HOME`
and `XDG_STATE_HOME` private, and point `IMPARTUS_TOKEN_CACHE` at a private
file. Use absolute, writable `IMPARTUS_TEMP_DIR` and `IMPARTUS_DOWNLOAD_LOCATION`
paths per job. Keep state and temporary files across retries. The token cache
must not be group or world readable. `IMPARTUS_HTTP_TIMEOUT` accepts 30s-60m.

```sh
impartus --version
impartus courses --json
impartus lectures --subject 10 --session 20 --json
impartus download --subject 10 --session 20 --ttid 501 --quality 720 --views left --events --audio-only=false --include-noaudio
```

Replace example IDs with the `subjectId`, `sessionId` and `ttid` from the
respective `data` arrays. Read stdout continuously. Require exit 0 and a final
`job.completed` record. For this single-view request, check
`artifacts[0].files[0].path` is a regular, non-symlink file inside the job's
output directory. Never treat an intermediate event or an existing file as
success. See [NDJSON](cli-events.md). Do not archive raw event streams in CI.

On failure, check disk space, ownership, FFmpeg and the state directory before
retrying. A library write failure can follow successful media publication.
If the process was interrupted, no terminal record may exist. Rerun the same
selection with the same temporary directory to reuse validated workspace state.
For a redacted path failure, choose a neutral directory and check the lecture
title for credential-like text. Do not disable scrubbing.

Test without an account using `TEST_REAL_FFMPEG=1 cargo test --locked -p impartus-cli --test worker`.
The default test substitutes a local muxer; both modes use a loopback upstream.

## Desktop QA

Run `make build-gui`, then `./gui/target/release/impartus-gui --demo` from
the repository root. Confirm the course list loads without signing in, filter
for Systems Programming, clear the filter and switch courses. Try 1, 2 and 3
for left, right and both. Check the toolbar at the minimum window width.
The demo checks navigation, not authenticated playback.

On Linux, `bash scripts/gui-smoke.sh gui/target/release/impartus-gui` uses
Xvfb, xauth and xdotool to check the native window, and GStreamer tools to
decode the bundled H.264 transport stream. `make test-gui` exercises the
headless view tree and loopback dual-player controls. For a live media check
with an authorized account, play a known dual-view recording, seek, change
views, pause and reopen it. Never capture real account screens or media in CI.
