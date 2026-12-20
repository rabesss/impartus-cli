# Rust CLI

Use `impartus --json` to discover the commands this build supports. Both
`courses` and `lectures` use normal sign-in before requesting metadata.
`doctor` and the loopback server use the project's `./config.json`. The
token cache defaults to `.token`; `tokenCachePath` in the config,
`IMPARTUS_TOKEN_CACHE`, and doctor's `--token-path` override it in that order.

For scripts, read the JSON envelope's `data` field:

- `library list` returns an array of records. Each has the latest `manifest`
  and a `files` array covering every recorded path. `library show ID` returns
  one such record.
- `library verify` returns an array even for a single ID. If verification
  finds a problem, the CLI exits nonzero and writes the envelope with the
  results to stderr. Empty list and verification results are `[]`.

With the `server` feature, `GET /api/v1/library/artifacts` returns HTTP 200
and `{"artifacts":[]}` for an empty library. If the database cannot be opened
or queried, it returns HTTP 503 and an error without an `artifacts` field.
