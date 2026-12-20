# Impartus CLI

[![CI](https://github.com/rabesss/impartus-cli/actions/workflows/ci.yml/badge.svg)](https://github.com/rabesss/impartus-cli/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)

A Rust command-line tool for listing, downloading, watching and streaming
lecture recordings from Impartus. It has a headless CLI with deterministic JSON
output, a durable course watcher, a local SQLite lecture library, an optional
loopback HTTP API, and a native desktop GUI built on the same core library.

## Features

- **Headless CLI**: every command except `play` can print one stable JSON
  envelope (`--json`) for scripts and agents.
- **Encrypted HLS downloads**: AES-128 segment decryption, multi-view joins,
  audio-only extraction, and resumable chunk downloads.
- **Durable watch**: polls configured courses and commits completed artifacts
  to the local library, with an NDJSON event stream (`--events`).
- **Streaming playback**: a loopback decrypting HLS proxy feeding a supervised
  mpv over private JSON IPC.
- **Local library**: SQLite (WAL) record of completed artifacts, their files,
  and verification state.
- **Media origin policy**: the session token is only sent to `baseUrl` and the
  listed `mediaOrigins`; strict mode refuses unlisted origins before sending.
- **Native GUI**: `gui/` holds a Rune desktop app that uses `impartus-core`
  directly.

## Quick start

### Install

```bash
# Release binary (linux or darwin; amd64 or arm64)
gh release download --repo rabesss/impartus-cli --pattern 'impartus_*_linux_amd64.tar.gz'
tar -xzf impartus_*_linux_amd64.tar.gz

# Container image
docker run --rm ghcr.io/rabesss/impartus-cli:main --help

# From source (Rust 1.98.1, the version CI pins)
git clone https://github.com/rabesss/impartus-cli
cd impartus-cli
make build-release        # target/release/impartus
```

Windows is not supported yet: private library state, scratch cleanup and
player IPC are Unix-only and fail closed elsewhere, so there are no Windows
release archives. CI still builds and tests the workspace on Windows.

Release binaries, the container image and every `make` build include the
`server` feature, so `impartus serve` works. A plain `cargo build` leaves it
out; add `--features server` to include it.

### Requirements

- **FFmpeg** in `PATH` for joins, remuxing and audio extraction.
- **mpv** in `PATH` for `impartus play`.
- An Impartus account for your institution.
- To build from source: Rust 1.98.1. The GUI also needs the system libraries
  its windowing stack uses (on Debian or Ubuntu, `libxkbcommon-dev` and a
  Wayland or X11 development set).

### Container usage

Mount the configuration read-only and provide writable download and temporary
directories:

```bash
mkdir -p downloads temp
docker run --rm \
  --volume "$PWD/config.json:/work/config.json:ro" \
  --volume "$PWD/downloads:/work/downloads" \
  --volume "$PWD/temp:/work/temp" \
  ghcr.io/rabesss/impartus-cli:main \
  download --subject 123 --session 456
```

The image runs as the non-root `impartus` user, so bind-mounted `downloads` and
`temp` directories must be writable by that user.

### Configuration

Commands read `--config-path <path>` when given, otherwise `./config.json`,
otherwise `$XDG_CONFIG_HOME/impartus/config.json` (or
`~/.config/impartus/config.json`). `IMPARTUS_*` environment variables override
the file.

1. Create a private configuration file:

```bash
make config-init
```

This copies `sample.config.json` to `config.json` with owner-only permissions
(`0600`). If `config.json` already exists, it only tightens the permissions.

2. Edit `config.json` with your credentials:

```json
{
  "username": "your_impartus_email@example.com",
  "password": "your_impartus_password",
  "baseUrl": "https://a.impartus.com/api",
  "mediaOrigins": [],
  "quality": "720",
  "views": "both",
  "downloadLocation": "./downloads"
}
```

#### Configuration options

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `username` | string | Yes | - | Impartus username (email) |
| `password` | string | Yes | - | Impartus password |
| `baseUrl` | string | Yes | - | Impartus API base URL: absolute HTTPS (loopback HTTP is allowed for local testing), no query or fragment |
| `mediaOrigins` | array of strings | No | `[]` | Additional exact origins (no path, query or fragment) allowed for authenticated playlist and media requests; remote origins must use HTTPS |
| `strictMediaOrigins` | bool | No | `false` | Refuse requests to any origin other than `baseUrl` and `mediaOrigins` before they are sent (see [Strict media origins](#strict-media-origins)) |
| `quality` | string | No | `"720"` | Video quality: `144`, `450`, `720` |
| `views` | string | No | `"both"` | Views: `left`, `right`, `both`, `first`, `second` |
| `downloadLocation` | string | No | `"./downloads"` | Output directory |
| `tokenCachePath` | string | No | `".token"` | Private bearer-token cache path |
| `tempDirLocation` | string | No | `"./temp"` | Temporary directory; failed downloads keep finished chunks here so a rerun resumes them |
| `audioOnly` | bool | No | `false` | Download audio only |
| `audioFormat` | string | No | `"mp3"` | Audio format: `mp3`, `m4a`, `aac`, `opus` |
| `skipNoAudio` | bool | No | `false` | Skip lectures with no audio track |
| `rateLimit` | float | No | `100` | Media request rate for playlists, segments and keys, retries included (0.1-100 req/s) |
| `apiRateLimit` | float | No | `2` | Sign-in, token check, course and lecture list request rate (0.1-20 req/s) |
| `downloadWorkersPerLecture` | int | No | `12` | Concurrent segment downloads per lecture (1-12); lectures download one at a time |
| `httpTimeout` | string | No | `"10m"` | Per-request timeout for login, API, playlist and media requests (30s-60m) |
| `retryBudget` | string | No | `"3m"` | Total backoff time one media chunk, stream info, playlist or key request may spend retrying 408, 429, 5xx, timeouts and connection resets (0s-30m; `0s` disables retries). Playback key requests cap it at 15s. Other 4xx responses are never retried |
| `enableJitter` | bool | No | `true` | Add up to 250ms of random delay before API requests and randomize retry backoff |
| `watch` | object | No | disabled | Durable watch settings (see [Watch options](#watch-options)) |
| `progressTracking` | object | No | disabled | Human `download` progress on stderr only, never in JSON or event mode |
| `slides` | bool | No | `false` | Deprecated. No slide downloads |
| `numWorkers` | int | No | `5` | Deprecated (1-50). Use `downloadWorkersPerLecture` for segments |
| `enablePipeline` | bool | No | `true` | Deprecated. Fetch and processing always overlap across segments |
| `decryptWorkersPerLecture` | int | No | `4` | Deprecated (1-10). Each segment worker handles its own decryption |
| `listenAddr` | string | No | `"127.0.0.1"` | Deprecated. Non-loopback values still fail validation unless `allowRemoteAccess` is true |
| `allowRemoteAccess` | bool | No | `false` | Deprecated. Cannot change the loopback-only bind |

Old settings still load and validate. Remove deprecated keys when convenient.
Saving preserves non-default legacy choices without adding deprecated defaults.
Set `progressTracking.enabled` to true for chunk counts and muxing notices.
`updateInterval` (500ms-10s, default 2s) limits intermediate updates. Optional
`showSpeed` and `showETA` use the last `speedWindowSize` samples (3-30, default
10). Speed counts newly fetched chunks per second, not resumed files. The
estimate covers remaining chunks, not FFmpeg time. Both displays default off.

Durations (`httpTimeout`, `retryBudget`, `watch.pollInterval` and
`progressTracking.updateInterval`) use Go's duration syntax: one or more
numbers, each with an optional decimal fraction and a unit (`ns`, `us`, `ms`,
`s`, `m`, `h`), such as `90s`, `1.5h` or `1h30m`. A bare `0` is also accepted;
a leading `+` or `-` is not.

On Unix the token cache is written through a mode-0600 temporary file and an
atomic rename, and read through a no-follow descriptor. A cache with group or
other permission bits, or a symlinked cache, is ignored and rewritten after the
next sign-in. Windows builds keep the session in memory and sign in for each
command.

For tuning profiles and failure symptoms, see
[Download performance tuning](docs/download-performance.md).

#### Watch options

The watcher polls Impartus and commits completed local artifacts. Downstream
tools consume the committed manifest or the NDJSON event stream.

```json
{
  "watch": {
    "enabled": true,
    "pollInterval": "10m",
    "maxLecturesPerCycle": 3,
    "maxRetries": 3,
    "quality": "144",
    "views": "left",
    "audioFormat": "mp3",
    "targets": [
      {"subjectId": 123, "sessionId": 456, "label": "Algorithms"}
    ]
  }
}
```

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `enabled` | bool | `false` | Validate the watch block on every command; `impartus watch` always validates it |
| `pollInterval` | string | `"5m"` | Delay between cycles (5m-24h) |
| `maxLecturesPerCycle` | int | `3` | New-lecture budget shared by all targets |
| `maxRetries` | int | `3` | Playlist and download attempts with bounded backoff |
| `targets` | array | none | Unique positive `subjectId`/`sessionId` pairs with optional labels; at least one is required |
| `quality` | string | `"144"` | Watch download quality |
| `views` | string | `"left"` | Watch view selection: `left`, `right`, or `both` |
| `audioFormat` | string | `"mp3"` | Watch audio output: `mp3`, `m4a`, `aac`, or `opus` |

Watch downloads are always audio-only and skip lectures marked as having no
audio.

#### Environment variables

Only these settings have environment overrides. Booleans accept `true`/`false`
and `1`/`0`.

| Environment variable | Config field |
|----------------------|--------------|
| `IMPARTUS_USERNAME` | `username` |
| `IMPARTUS_PASSWORD` | `password` |
| `IMPARTUS_BASE_URL` | `baseUrl` |
| `IMPARTUS_MEDIA_ORIGINS` | `mediaOrigins` (comma-separated) |
| `IMPARTUS_STRICT_MEDIA_ORIGINS` | `strictMediaOrigins` |
| `IMPARTUS_QUALITY` | `quality` |
| `IMPARTUS_VIEWS` | `views` |
| `IMPARTUS_DOWNLOAD_LOCATION` | `downloadLocation` |
| `IMPARTUS_TOKEN_CACHE` | `tokenCachePath` |
| `IMPARTUS_TEMP_DIR` | `tempDirLocation` |
| `IMPARTUS_TEMP_DIR_LOCATION` | `tempDirLocation` (wins over `IMPARTUS_TEMP_DIR`) |
| `IMPARTUS_AUDIO_ONLY` | `audioOnly` |
| `IMPARTUS_AUDIO_FORMAT` | `audioFormat` |
| `IMPARTUS_SKIP_NO_AUDIO` | `skipNoAudio` |
| `IMPARTUS_RATE_LIMIT` | `rateLimit` |
| `IMPARTUS_API_RATE_LIMIT` | `apiRateLimit` |
| `IMPARTUS_HTTP_TIMEOUT` | `httpTimeout` |
| `IMPARTUS_RETRY_BUDGET` | `retryBudget` |
| `IMPARTUS_ENABLE_JITTER` | `enableJitter` |
| `IMPARTUS_SLIDES` | `slides` (deprecated) |
| `IMPARTUS_NUM_WORKERS` | `numWorkers` (deprecated) |
| `IMPARTUS_ENABLE_PIPELINE` | `enablePipeline` (deprecated) |
| `IMPARTUS_LISTEN_ADDR` | `listenAddr` (deprecated) |
| `IMPARTUS_ALLOW_REMOTE_ACCESS` | `allowRemoteAccess` (deprecated) |
| `IMPARTUS_PROGRESS_TRACKING_ENABLED` | `progressTracking.enabled` |
| `IMPARTUS_WATCH_ENABLED` | `watch.enabled` |
| `IMPARTUS_WATCH_POLL_INTERVAL` | `watch.pollInterval` |
| `IMPARTUS_WATCH_MAX_LECTURES_PER_CYCLE` | `watch.maxLecturesPerCycle` |
| `IMPARTUS_WATCH_MAX_RETRIES` | `watch.maxRetries` |
| `IMPARTUS_WATCH_QUALITY` | `watch.quality` |
| `IMPARTUS_WATCH_VIEWS` | `watch.views` |
| `IMPARTUS_WATCH_AUDIO_FORMAT` | `watch.audioFormat` |

#### Strict media origins

By default, a media request to an origin outside `baseUrl` and `mediaOrigins`
is still sent, but without the bearer token. Public CDN segments keep working,
and a 401 or 403 from such an origin is reported as "not in mediaOrigins"
rather than as a login failure. A redirect from a listed origin to an unlisted
one is always refused.

Set `strictMediaOrigins: true` (or `IMPARTUS_STRICT_MEDIA_ORIGINS=true`) to
refuse requests to unlisted origins before anything is sent. The error names
only the refused `scheme://host[:port]`:

```text
media origin https://cdn.example.com is not in mediaOrigins (IMPARTUS_MEDIA_ORIGINS); strictMediaOrigins refused the request before it was sent
```

If the origin looks like it contains the login token, the error withholds it.
Add the origin to `mediaOrigins` if you trust it. Strict mode is off by default
because lectures whose playlists name an unlisted CDN would stop downloading.

## CLI usage

```text
impartus <command> [flags]

  version    impartus version [--json]
  courses    impartus courses [--json]
  lectures   impartus lectures -s <subject> -S <session> [--json]
  download   impartus download -s <subject> -S <session> [flags] [--json]
  watch      impartus watch [-s <subject> -S <session>] [--interval <dur>] [--json]
  play       impartus play -s <subject> -S <session> [-l <lecture> | --ttid <id>]
  doctor     impartus doctor [--json]
  library    impartus library <list|show|verify> [flags] [--json]
  serve      impartus serve [--port <1-65535>] [--json]
```

`impartus <command> --help` lists each command's flags. `courses`, `lectures`,
`download`, `watch`, `play` and `doctor` accept `--config-path <path>`.
`--json` prints one machine-readable envelope on stdout; `play` does not
support it.

### Download and play flags

| Flag | Description |
|------|-------------|
| `-s, --subject <id>` and `-S, --session <id>` | Course to read |
| `--ttid <id>` | Exactly one lecture by its upstream id |
| `--start <n>`, `--end <n>` | Lecture range (1-based) |
| `-l, --lecture <n>` | One lecture by number (`play`) |
| `--quality <720\|450\|144>` | Stream quality |
| `--views <left\|right\|both>` | Camera views |
| `--audio-only`, `--format <mp3\|m4a\|aac\|opus>` | Extract audio. Use `--audio-only=false` to override an audio-only config; omit to inherit (`download`) |
| `-o, --output <dir>` | Output directory (`download`) |
| `--skip-no-audio`, `--include-noaudio` | Skip or keep lectures without audio |
| `--reuse-verified` | Reuse a verified local copy instead of downloading (`download`) |
| `--events` | NDJSON lifecycle events on stdout (`download`) |
| `--mpv-mode <ipc\|legacy>` | Player supervision mode (`play`) |
| `--library-path <path>` | Library database location |

```bash
impartus download -s 123 -S 456 --start 1 --end 5
impartus download -s 123 -S 456 --ttid 7890 --reuse-verified
impartus download -s 123 -S 456 --audio-only --format opus -o ./audio
impartus play -s 123 -S 456 -l 3
impartus doctor
impartus library verify --hash
```

A failed or interrupted download keeps its finished chunks in
`tempDirLocation`; rerunning the same command fetches only the missing ones.

### Durable watch

`impartus watch` reads `watch.targets`, or takes one target through
`--subject/-s` and `--session/-S`. `--json`, `--once`, `--dry-run` and
`--force` each run one cycle; otherwise the command sleeps for
`watch.pollInterval` between cycles until it is signaled.

| Flag | Description |
|------|-------------|
| `--subject,-s` and `--session,-S` | Replace configured targets with one course |
| `--interval` | Override the polling interval |
| `--output,-o` | Override the download directory |
| `--once` | Run one cycle and exit |
| `--dry-run` | Discover and report without media or job changes |
| `--events` | Emit NDJSON lifecycle records to stdout |
| `--force` | Redownload a present committed artifact for one cycle |
| `--library-path` | Library database location |

A failed target is recorded but does not stop later targets. See
[`docs/cli-events.md`](docs/cli-events.md) for the event stream contract.

### Playback

The default `ipc` mode starts mpv idle with user configuration and scripts
disabled, verifies an owner-private IPC socket, and sends the tokenized
loopback stream URL only over that socket. mpv runs without the account
environment variables and is killed if the player session is dropped. The
local HLS proxy accepts only its loopback Host and unguessable session paths.
`legacy` is an explicit blocking launch; an IPC failure never falls back to it.

### Local lecture library

Completed artifacts, their files and watch jobs live in
`$XDG_STATE_HOME/impartus/library.db` (or `~/.local/state/impartus/library.db`).
`impartus play` keeps resume positions in `stream-progress.json` in the same
directory and mirrors them into the library for downloaded lectures. On Unix
the directory is mode `0700` and its files `0600`. The store uses WAL, foreign
keys and forward-only migrations.

`library verify [artifact-id]` checks every recorded file's type and size
without deleting anything. `--container` also checks the container signature,
`--hash` rechecks SHA-256, and `--latest` checks the latest manifest instead
of the stored file rows.

### Loopback API server

```bash
impartus serve --port 8080
```

The server binds to 127.0.0.1 and rejects requests whose `Host` or `Origin` is
not loopback. `serve --json` validates the configuration and exits without
serving. Routes:

| Route | Description |
|-------|-------------|
| `GET /api/v1/health` | Liveness and version |
| `GET /api/v1/doctor` | The `impartus doctor` report |
| `GET /api/v1/library/artifacts` | Completed artifact IDs in the local library |

See the [OpenAPI contract](docs/openapi.yaml) for response types and disk
side effects. For unattended downloads use the [worker and migration runbook](docs/operations.md),
not a network listener.

## GUI

```bash
make build-gui            # gui/target/release/impartus-gui
./gui/target/release/impartus-gui --demo
```

The GUI is a separate Cargo workspace because Rune pins patched windowing and
graphics crates. The release workflow builds a separate Linux x86-64 archive
(`impartus-gui_<version>_linux_amd64.tar.gz`, Ubuntu 24.04, glibc). Extract it
and run `./impartus-gui --demo` without credentials. It needs a graphical
session, a graphics driver, libxkbcommon and GStreamer with base, good, bad
and libav plugins for video. Install FFmpeg for downloads. See the
[desktop QA steps](docs/operations.md#desktop-qa) before using a real account.

## Development

```bash
make lint test            # CLI and core
make lint-gui test-gui    # GUI workspace
make policy               # repository policy tests (Python 3 with PyYAML)
make security             # gitleaks, cargo-audit, cargo-deny and trivy, if installed
make run-api              # loopback API server on port 8080
make help                 # every target
```

| Path | Contents |
|------|----------|
| `crates/impartus-core` | API client, HLS download and decryption, streaming proxy, player supervision, library, watch |
| `crates/impartus-cli` | The `impartus` binary and the optional loopback server |
| `gui/impartus-gui` | Native Rune desktop app |
| `tests/policy` | Checks on workflows, the Dockerfile, release config and repository hygiene |

See [Contributing](CONTRIBUTING.md) for local checks and the
[review contract](REVIEW.md) for how to report findings.

## Documentation

- [Architecture](docs/architecture.md)
- [CLI NDJSON events](docs/cli-events.md)
- [Download performance tuning](docs/download-performance.md)
- [Review checklist](docs/review-checklist.md)
- [Security policy](SECURITY.md)

## License

MIT. See [LICENSE](LICENSE).
