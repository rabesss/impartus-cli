# Download performance tuning

`impartus download` and `impartus watch` process selected lectures one at a
time. Within a lecture, `downloadWorkersPerLecture` bounds how many HLS
segments are fetched at once, and every playlist, segment and key request is
paced by `rateLimit`. The shipped defaults favor throughput on stable
connections:

```json
{
  "downloadWorkersPerLecture": 12,
  "rateLimit": 100
}
```

If the upstream media proxy becomes unreliable, use the balanced profile:

```json
{
  "downloadWorkersPerLecture": 6,
  "rateLimit": 10
}
```

The balanced profile reduces pressure on the upstream server. On one real
Impartus connection it captured most of the available throughput with fewer
requests in flight. That measurement is connection-specific, so it is guidance
rather than a universal fastest setting.

## Choosing a profile

| Situation | Download workers | Rate limit (requests/s) |
| --- | ---: | ---: |
| Stable connection; maximize throughput | 12 | 100 |
| Shared Wi-Fi or intermittent upstream | 6 | 10 |
| Troubleshooting repeated upstream failures | 3 | 5 |

`rateLimit` spaces media requests evenly, retries included, so it never allows
a burst above the configured rate. Start the troubleshooting profile at 5
requests per second, then tune within 5-10 only after successful downloads.
Transient failures (5xx, 408, 429, timeouts, connection resets) are retried
with exponential backoff until `retryBudget` is spent.

## Tuning safely

1. Test one representative lecture at a time.
2. Change only one setting between runs.
3. Compare completed downloads, not partial transfer speed.
4. Validate the output with `ffprobe` or by playing it before keeping a new
   profile.
5. Never commit `config.json`; it contains credentials.

Repeated chunk retries or an HTTP status such as `516` shows that requests are
failing, but does not by itself prove an upstream timeout. Explicit timeout
diagnostics name the timeout, for example `operation timed out` or
`error sending request ... timed out`. For transient failures, wait
and retry with the balanced profile. More local workers cannot make an
unavailable upstream server faster and can make failures more frequent.

Downloads preserve chunk order, bound in-flight memory, keep finished chunks
for a resumed rerun, and support cooperative cancellation. If a download still
fails consistently at the balanced or troubleshooting profile, capture the
sanitized error and open an issue.
