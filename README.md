# Impartus CLI

[![CI](https://github.com/rabesss/impartus-cli/actions/workflows/ci.yml/badge.svg)](https://github.com/rabesss/impartus-cli/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)

A Rust command-line tool for listing, downloading, watching and streaming
lecture recordings from Impartus. It has a headless CLI with deterministic JSON
output, a durable course watcher, a local SQLite lecture library, an optional
loopback HTTP API, and a native desktop GUI built on the same core library.

## Features

- **Headless CLI**: every command can print one stable JSON envelope (`--json`)
  for scripts and agents.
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

Release binaries and the container image are built with the `server` feature,
so `impartus serve` works. A plain `cargo build` leaves it out; add
`--features server` to include it.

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

1. Create a private configuration file:

```bash
make config-init
```

This copies the sample when `config.json` does not exist and sets owner-only
permissions (`0600`). If the file already exists, the command only tightens its
permissions and never overwrites your configuration. You can apply the same
protection manually with `chmod 600 config.json`.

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
| `baseUrl` | string | Yes | - | Impartus API base URL |
| `mediaOrigins` | array of strings | No | `[]` | Additional exact HTTPS origins allowed for authenticated playlist/media requests; loopback HTTP is allowed for local testing |
| `strictMediaOrigins` | bool | No | `false` | Refuse playlist, segment, key, slide and redirect requests to any origin other than `baseUrl` and `mediaOrigins` before they are sent. Off by default, so media on a CDN origin you have not listed keeps working: such an origin is contacted without the login. Turn it on once `mediaOrigins` lists every CDN your lectures use. A refusal names the origin to add (see [Strict media origins](#strict-media-origins)) |
| `quality` | string | No | `"720"` | Video quality: `144`, `450`, `720` |
| `views` | string | No | `"both"` | Views: `left`, `right`, `both`, `first`, `second` |
| `downloadLocation` | string | No | `"./downloads"` | Output directory |
| `tokenCachePath` | string | No | `".token"` | Private bearer-token cache path; `IMPARTUS_TOKEN_CACHE` overrides it |
| `tempDirLocation` | string | No | `"./temp"` | Temporary directory; failed downloads keep finished chunks here so a rerun resumes them (see [Resuming failed downloads](#resuming-failed-downloads)) |
| `slides` | bool | No | `false` | Not used yet: accepted so existing configs keep loading. Was: download slides alongside video |
| `audioOnly` | bool | No | `false` | Download audio only |
| `audioFormat` | string | No | `"mp3"` | Audio format: `mp3`, `m4a`, `aac`, `opus` |
| `numWorkers` | int | No | `5` | Not used yet: accepted so existing configs keep loading. Lectures download one at a time; `downloadWorkersPerLecture` bounds segment concurrency (1-50) |
| `rateLimit` | float | No | `100` | Media request rate for playlists, segments and keys, including retries (0.1-100 req/sec) |
| `apiRateLimit` | float | No | `2` | Sign-in, token check, course and lecture list request rate (0.1-20 req/sec) |
| `enablePipeline` | bool | No | `true` | Not used yet: accepted so existing configs keep loading. Downloads always use the bounded concurrent path |
| `downloadWorkersPerLecture` | int | No | `12` | Download workers per lecture (1-12) |
| `decryptWorkersPerLecture` | int | No | `4` | Not used yet: accepted so existing configs keep loading. Segments are decrypted as they arrive (1-10) |
| `httpTimeout` | string | No | `"10m"` | Timeout for the shared upstream HTTP client, including login, API, playlist, and media requests (30s-60m) |
| `retryBudget` | string | No | `"3m"` | How long one media chunk, stream info, playlist or key request keeps retrying transient failures (5xx including 516, 408, 429, timeouts, connection resets) with jittered exponential backoff (0s-30m; `0s` disables retries). Only the time spent waiting between attempts counts against the budget; each attempt is bounded separately by `httpTimeout`, so a timed-out request can still be retried. Playback key requests cap the budget at 15s. 401 and other 4xx responses are never retried |
| `enableJitter` | bool | No | `true` | Add up to 250ms of random delay before API requests and randomize retry backoff |
| `skipNoAudio` | bool | No | `false` | Skip lectures with no audio track |
| `listenAddr` | string | No | `"127.0.0.1"` | Not used yet: accepted so existing configs keep loading. `impartus serve` always binds 127.0.0.1 |
| `allowRemoteAccess` | bool | No | `false` | Not used yet: accepted so existing configs keep loading. The server is never exposed beyond loopback |
| `progressTracking` | object | No | see below | Not used yet: accepted so existing configs keep loading. Values are still validated |
| `watch` | object | No | disabled | Generic durable lecture auto-download configuration |

On Unix the token cache is written through a mode-0600 temporary file and an
atomic same-directory rename, and read through a no-follow descriptor. A cache
with group or other permission bits, or a symlinked cache, is ignored and
rewritten after the next successful sign-in; point `tokenCachePath` or
`IMPARTUS_TOKEN_CACHE` directly at the regular target file. Windows builds do
not write a token cache: until the cache gets an owner-only DACL, the session
stays in memory and each command signs in again.

For practical tuning profiles, failure symptoms, and a safe way to benchmark
your connection, see [Download performance tuning](docs/download-performance.md).

#### Progress tracking options

The Rust CLI does not draw progress bars yet. These fields are validated so a
bad value is still reported.

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `enabled` | bool | `false` | Enable all progress bars in human-readable mode; JSON mode remains quiet |
| `showSpeed` | bool | `false` | Include download speed in the aggregate progress status |
| `showETA` | bool | `false` | Include estimated time remaining in the aggregate progress status |
| `updateInterval` | string | `"2s"` | Speed-sampling interval (500ms-10s) |
| `speedWindowSize` | int | `10` | Number of samples used for the speed moving average (3-30) |

#### Watch options

The watcher owns Impartus polling and completed local artifacts only. Configure
one or more course targets; downstream tools consume the committed manifest or
the NDJSON event stream independently.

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
| `enabled` | bool | `false` | Validate and enable configured watch targets |
| `pollInterval` | string | `"5m"` | Delay between cycles, from 5 minutes to 24 hours |
| `maxLecturesPerCycle` | int | `3` | Global new-lecture budget across all targets |
| `maxRetries` | int | `3` | Playlist/download attempts with bounded backoff |
| `targets` | array | none | Unique `subjectId`/`sessionId` pairs with optional display labels |
| `quality` | string | `"144"` | Watch download quality |
| `views` | string | `"left"` | Watch view selection: `left`, `right`, or `both` |
| `audioFormat` | string | `"mp3"` | Watch audio output: `mp3`, `m4a`, `aac`, or `opus` |

Watch downloads are always audio-only and skip lectures marked as having no
audio. There are no remote-provider credentials or routing fields in this
configuration.

#### Environment variables

Only the settings listed below have environment-variable overrides. Settings absent from this table must be configured in JSON.

| Environment variable | Config field | Notes |
|----------------------|--------------|-------|
| `IMPARTUS_USERNAME` | `username` | Required unless supplied in JSON |
| `IMPARTUS_PASSWORD` | `password` | Required unless supplied in JSON |
| `IMPARTUS_BASE_URL` | `baseUrl` | Required unless supplied in JSON |
| `IMPARTUS_MEDIA_ORIGINS` | `mediaOrigins` | Comma-separated exact origins; remote origins must use HTTPS |
| `IMPARTUS_STRICT_MEDIA_ORIGINS` | `strictMediaOrigins` | Boolean |
| `IMPARTUS_QUALITY` | `quality` | `144`, `450`, or `720` |
| `IMPARTUS_VIEWS` | `views` | `left`, `right`, `both`, `first`, or `second` |
| `IMPARTUS_DOWNLOAD_LOCATION` | `downloadLocation` | Output directory |
| `IMPARTUS_TOKEN_CACHE` | `tokenCachePath` | Private bearer-token cache path; defaults to legacy `.token` |
| `IMPARTUS_TEMP_DIR` | `tempDirLocation` | Temporary directory |
| `IMPARTUS_TEMP_DIR_LOCATION` | `tempDirLocation` | Compatibility alias for the shorter temporary-directory variable |
| `IMPARTUS_AUDIO_FORMAT` | `audioFormat` | `mp3`, `m4a`, `aac`, or `opus` |
| `IMPARTUS_HTTP_TIMEOUT` | `httpTimeout` | Duration between 30s and 60m (for example `90s`, `10m`) |
| `IMPARTUS_RETRY_BUDGET` | `retryBudget` | Duration between 0s and 30m |
| `IMPARTUS_LISTEN_ADDR` | `listenAddr` | Non-loopback values also require remote-access opt-in |
| `IMPARTUS_AUDIO_ONLY` | `audioOnly` | Boolean |
| `IMPARTUS_SLIDES` | `slides` | Boolean |
| `IMPARTUS_SKIP_NO_AUDIO` | `skipNoAudio` | Boolean |
| `IMPARTUS_ALLOW_REMOTE_ACCESS` | `allowRemoteAccess` | Boolean |
| `IMPARTUS_ENABLE_PIPELINE` | `enablePipeline` | Boolean; `false` preserves the legacy serial path |
| `IMPARTUS_ENABLE_JITTER` | `enableJitter` | Boolean |
| `IMPARTUS_PROGRESS_TRACKING_ENABLED` | `progressTracking.enabled` | Boolean; controls all progress bars |
| `IMPARTUS_NUM_WORKERS` | `numWorkers` | Integer from 1-50 |
| `IMPARTUS_RATE_LIMIT` | `rateLimit` | Number from 0.1-100 |
| `IMPARTUS_API_RATE_LIMIT` | `apiRateLimit` | Number from 0.1-20 |
| `IMPARTUS_WATCH_ENABLED` | `watch.enabled` | Boolean |
| `IMPARTUS_WATCH_POLL_INTERVAL` | `watch.pollInterval` | Duration from 5m to 24h |
| `IMPARTUS_WATCH_MAX_LECTURES_PER_CYCLE` | `watch.maxLecturesPerCycle` | Positive integer |
| `IMPARTUS_WATCH_MAX_RETRIES` | `watch.maxRetries` | Positive integer |
| `IMPARTUS_WATCH_QUALITY` | `watch.quality` | `144`, `450`, or `720` |
| `IMPARTUS_WATCH_VIEWS` | `watch.views` | `left`, `right`, or `both` |
| `IMPARTUS_WATCH_AUDIO_FORMAT` | `watch.audioFormat` | `mp3`, `m4a`, `aac`, or `opus` |

#### Strict media origins

By default, a media request whose URL names an origin outside `baseUrl` and
`mediaOrigins` is still sent, but without the login (the bearer token is
withheld). Public CDN segments keep working, and a 401 or 403 from such an
origin is reported as "not in mediaOrigins" rather than as a login failure. A
redirect from a listed origin to an unlisted one is already refused by default,
with a generic error.

Set `strictMediaOrigins: true` (or `IMPARTUS_STRICT_MEDIA_ORIGINS=true`) to
refuse requests to unlisted origins before anything is sent. Refused requests
and redirects then return an error that names only the refused
`scheme://host[:port]`, for example:

```text
media origin https://cdn.example.com is not in mediaOrigins (IMPARTUS_MEDIA_ORIGINS); strictMediaOrigins refused the request before it was sent
```

If the refused origin looks like it contains the login token, the error leaves
the origin out and says it was withheld; it is still the same strict refusal.

Add that origin to `mediaOrigins` if you trust it. The option is off by default
because lectures whose playlists name a CDN not yet listed in `mediaOrigins`
would otherwise stop downloading.

#### Validation rules

- `username` and `password` are required
- `baseUrl` must be an absolute HTTP(S) URL without query or fragment; remote HTTP is rejected (loopback HTTP is allowed for local testing)
- `mediaOrigins` entries must be exact HTTP(S) origins without paths, query, or fragments; remote entries must use HTTPS
- `quality` must be one of: `144`, `450`, `720`
- `views` must be one of: `left`, `right`, `both`, `first`, `second`
- `numWorkers` must be between 1-50
- `rateLimit` must be between 0.1-100
- `httpTimeout` must be between 30s-60m
- `retryBudget` must be between 0s-30m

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

`impartus <command> --help` lists each command's flags. Every command accepts
`--config-path <path>` where it reads configuration, and `--json` for one
machine-readable envelope on stdout.

### Download and play flags

| Flag | Description |
|------|-------------|
| `-s, --subject <id>` and `-S, --session <id>` | Course to read |
| `--ttid <id>` | Exactly one lecture by its upstream id |
| `--start <n>`, `--end <n>` | Lecture range (1-based) |
| `-l, --lecture <n>` | One lecture by number (`play`) |
| `--quality <720\|450\|144>` | Stream quality |
| `--views <left\|right\|both>` | Camera views |
| `--audio-only`, `--format <mp3\|m4a\|aac\|opus>` | Audio extraction (`download`) |
| `-o, --output <dir>` | Output directory (`download`) |
| `--skip-no-audio`, `--include-noaudio` | Skip or keep lectures without audio |
| `--reuse-verified` | Reuse a verified local copy instead of downloading |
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
`--subject/-s` and `--session/-S`. JSON mode, `--dry-run` and `--once` each run
one cycle; otherwise the command sleeps for `watch.pollInterval` between cycles
until it is signaled.

| Flag | Description |
|------|-------------|
| `--subject,-s` and `--session,-S` | Replace configured targets with one course |
| `--interval` | Override the polling interval |
| `--output,-o` | Override the download directory |
| `--once` | Run one cycle and exit |
| `--dry-run` | Discover and report without media or job changes |
| `--events` | Emit NDJSON lifecycle records to stdout |
| `--force` | Redownload a present committed artifact for one cycle |

The per-cycle budget is shared across targets. A failed target is recorded but
does not stop later targets. See [`docs/cli-events.md`](docs/cli-events.md) for
the event stream contract.

### Playback

The default `ipc` mode starts mpv idle with user configuration and scripts
disabled, verifies an owner-private IPC socket, and sends the tokenized
loopback stream URL only over that socket. mpv runs without the account
environment variables and is killed if the player session is dropped. The
local HLS proxy accepts only its loopback Host and unguessable session paths.
`legacy` keeps the older blocking launch as an explicit option; an IPC failure
never falls back to it.

### Local lecture library

Completed artifacts, their files, playback resume state and watch jobs live in
`$XDG_STATE_HOME/impartus/library.db` (or `~/.local/state/impartus/library.db`).
On Unix the directory is mode `0700` and the database `0600`. The store uses
WAL, foreign keys and forward-only migrations. `library verify` checks file
type and size without deleting anything; `--hash` also rechecks SHA-256.

### Loopback API server

```bash
impartus serve --port 8080
```

The server binds to loopback and rejects requests whose `Host` or `Origin` is
not loopback. Routes:

| Route | Description |
|-------|-------------|
| `GET /api/v1/health` | Liveness and version |
| `GET /api/v1/doctor` | The `impartus doctor` report |
| `GET /api/v1/library/artifacts` | Completed artifacts in the local library |

## GUI

```bash
make build-gui            # gui/target/release/impartus-gui
```

The GUI is a separate Cargo workspace because Rune pins patched windowing and
graphics crates. It is checked in CI (fmt, clippy, tests) but is not yet part
of the release archives.

## Development

```bash
make lint test            # CLI and core
make lint-gui test-gui    # GUI workspace
make policy               # repository policy tests (Python 3 with PyYAML)
make security             # gitleaks, cargo-audit, cargo-deny and trivy, if installed
```

| Path | Contents |
|------|----------|
| `crates/impartus-core` | API client, HLS download and decryption, streaming proxy, player supervision, library, watch |
| `crates/impartus-cli` | The `impartus` binary and the optional loopback server |
| `gui/impartus-gui` | Native Rune desktop app |
| `tests/policy` | Checks on workflows, the Dockerfile, release config and repository hygiene |

CI runs fmt, clippy and tests (default and all features), a Windows test job,
the GUI checks, a container build with an ffmpeg smoke test, and the policy
tests. See [Contributing](CONTRIBUTING.md) for local checks and the
[review contract](REVIEW.md) for how to report findings.

## Documentation

- [Architecture](docs/architecture.md)
- [CLI NDJSON events](docs/cli-events.md)
- [Download performance tuning](docs/download-performance.md)
- [Review checklist](docs/review-checklist.md)
- [Security policy](SECURITY.md)

## License

MIT. See [LICENSE](LICENSE).
