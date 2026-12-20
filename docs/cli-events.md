# CLI NDJSON Events

`impartus download --events` and `impartus watch --events` write one JSON object
per line to stdout. This mode is intended for local automation that needs a
durable completed-artifact boundary. It is mutually exclusive with the global
`--json` response envelope.

## Envelope

Every record contains:

| Field | Type | Meaning |
|-------|------|---------|
| `schemaVersion` | integer | `1` |
| `event` | string | Lifecycle event name |
| `jobId` | string | Opaque `job-` identifier for this command run |
| `command` | string | `download` or `watch` |
| `timestamp` | string | UTC RFC 3339 timestamp |

Optional `status`, `target`, `lecture`, `artifactId`, `artifact`, `artifacts`,
`outputs`, `details`, and `error` fields carry event-specific data. URLs, credentials, playlist keys, and
provider routing are never part of this contract. Before writing a record, the
writer scrubs every serialized string, including nested artifact fields and
`details` values and object keys:

- The value under an object key that names a credential (such as `password`,
  `token`, `authorization`, `cookie`, `client_secret`, `pwd`, `jwt` or
  `sessionid`) becomes the string `REDACTED`, whatever its type. Numbers,
  booleans, arrays and objects under such a key are replaced too.
- A string that assigns a credential (`token=...`, `password: ...`,
  `"accessToken":"..."`, `X-Api-Key: ...`, `Bearer ...` or `Basic ...`, with or
  without quotes around the value, or percent-encoded such as
  `password%3D...`) is replaced whole with `REDACTED`. Prose that only mentions
  these words, such as "username and password are required", is kept.
- An object key that itself contains a credential is scrubbed like any other
  string and its value becomes `REDACTED`. Two such keys can collapse into one.
- In a URL, user info and the values of credential query parameters become
  `REDACTED` and the rest of the URL is kept. A URL that cannot be parsed
  becomes `[REDACTED_URL]`.
- A string longer than 64 KiB becomes `REDACTED`.

The integer `sessionId` lecture identifier is kept. Scrubbing works on the
serialized copy and does not modify caller-owned data. `details` is serialized
with `serde_json`; a value that fails to serialize is not written as a partial
record.

## Event order

A successful stream begins with `job.started`, may contain zero or more
lecture/artifact events, and ends with exactly one `job.completed`. A failed or
canceled stream ends with exactly one `job.failed` or `job.canceled`. The writer
rejects any record after a terminal event and synchronously reports output
errors to the command.

Successful commands exit 0. Watch signal cancellation emits `job.canceled`
before exiting 130. A startup error or interrupted one-shot download can
exit nonzero with no terminal record. If stdout rejects the terminal write, the
command exits 1 and does not loop trying to write another terminal record.

Watch can emit:

- `lecture.started`
- `lecture.progress` after final media is published and validated
- `lecture.completed` with the validated manifest and output paths
- `lecture.failed`

Every lecture event carries its canonical top-level `artifactId`. One-shot
download emits `lecture.started` and `lecture.completed`
while producing each lecture, then puts the complete validated manifest batch
in the `artifacts` field of `job.completed` only after it has been recorded in
the local library.

`download --reuse-verified` is the exception: a lecture whose latest library
materialization already passes digest and container checks emits
`lecture.started` then `lecture.completed` with `details.stage` set to
`"artifact_reused"`, and no `lecture.progress`. Reused lectures emit that pair
first, in selection order, before any lecture that still downloads. If media
was published but its library commit did not complete, events mode fails
closed with `job.failed`. One-shot event mode also fails if a returned path
would be changed by redaction. `progressTracking` never adds NDJSON records.

Watcher startup recovery emits `lecture.completed` with `details.recovered`
set to `true` and the durable `details.libraryJobId` before the first lecture
cycle, so consumers receive the same verified paths without repeating an
Impartus download.

## Completed lecture example

```json
{"schemaVersion":1,"event":"lecture.completed","jobId":"job-...","command":"watch","timestamp":"2026-08-09T12:00:00Z","target":{"subjectId":123,"sessionId":456},"lecture":{"ttid":789,"seqNo":4,"topic":"Graph traversal"},"artifactId":"impartus:v1:...","artifact":{"schemaVersion":1,"artifactId":"impartus:v1:...","lecture":{"ttid":789,"instituteId":10,"subjectId":123,"sessionId":456,"seqNo":4,"topic":"Graph traversal","startTime":"2026-08-09T09:00:00Z","durationSeconds":3600,"professor":"Ada","institute":"Example Institute","noAudio":false},"selection":{"views":"left","quality":"144","audioOnly":true,"audioFormat":"mp3"},"files":[{"path":"/home/user/lectures/Graph traversal.mp3","role":"audio","view":"left","container":"mp3","bytes":1048576}],"producedAt":"2026-08-09T12:00:00Z","producer":{"name":"impartus","version":"dev"}}}
```

Consumers should treat `artifact.artifactId` as the logical identity and each
`artifact.files[].path` as a verified local materialization. They must not infer
completion from `lecture.started` or an output filename.
