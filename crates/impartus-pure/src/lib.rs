//! Pure byte-level helpers shared by `impartus-core`, kept inside the subset
//! that google/anneal's MIR Profile v2 can verify: no dependencies, no
//! allocation, no closures, iterators, generics or trait calls. See
//! `anneal/` for the request and Lean specifications.

#![no_std]
#![forbid(unsafe_code)]

/// Largest AES key [`derive_decryption_key`] can produce.
pub const MAX_KEY_LEN: usize = 32;

/// Go's `time.Duration` is an `int64` nanosecond count.
pub const GO_MAX_DURATION_NANOS: u64 = 9_223_372_036_854_775_807;

/// Returns the length of `buf` without its PKCS#7 padding, or `buf.len()`
/// when the padding is absent or invalid (Go `removePKCS7Padding` parity).
pub fn pkcs7_unpadded_len(buf: &[u8]) -> usize {
    let n = buf.len();
    if n == 0 {
        return n;
    }
    let last = buf[n - 1];
    let pad = last as usize;
    if pad == 0 || pad > 16 || pad > n {
        return n;
    }
    let start = n - pad;
    let mut i = start;
    while i < n {
        if buf[i] != last {
            return n;
        }
        i += 1;
    }
    start
}

/// Derives the AES key from raw Impartus key-endpoint bytes: drops the
/// 2-byte header and writes the remaining bytes reversed into `out`.
/// Returns the key length, or `None` unless it is 16, 24 or 32.
pub fn derive_decryption_key(raw: &[u8], out: &mut [u8; MAX_KEY_LEN]) -> Option<usize> {
    let n = raw.len();
    if n < 2 {
        return None;
    }
    let key_len = n - 2;
    if key_len != 16 && key_len != 24 && key_len != 32 {
        return None;
    }
    let mut i = 0;
    while i < key_len {
        out[i] = raw[n - 1 - i];
        i += 1;
    }
    Some(key_len)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DurationError {
    Invalid,
    BadUnit,
    Overflow,
}

/// Parses a Go `time.ParseDuration` string of non-negative integer
/// components (`"1h30m"`, `"250ms"`, `"0"`) into nanoseconds. Totals above
/// `i64::MAX` nanoseconds are an [`DurationError::Overflow`], as in Go.
pub fn parse_go_duration_nanos(s: &[u8]) -> Result<u64, DurationError> {
    let n = s.len();
    if n == 1 && s[0] == b'0' {
        return Ok(0);
    }
    if n == 0 {
        return Err(DurationError::Invalid);
    }
    let mut i = 0;
    let mut total: u64 = 0;
    while i < n {
        let num_start = i;
        let mut value: u64 = 0;
        while i < n && is_digit(s[i]) {
            value = match value.checked_mul(10) {
                Some(v) => v,
                None => return Err(DurationError::Overflow),
            };
            value = match value.checked_add((s[i] - b'0') as u64) {
                Some(v) => v,
                None => return Err(DurationError::Overflow),
            };
            i += 1;
        }
        if i == num_start {
            return Err(DurationError::Invalid);
        }
        let unit_start = i;
        while i < n && !is_digit(s[i]) {
            i += 1;
        }
        let unit = match go_duration_unit_nanos(s, unit_start, i) {
            Some(u) => u,
            None => return Err(DurationError::BadUnit),
        };
        let nanos = match value.checked_mul(unit) {
            Some(v) => v,
            None => return Err(DurationError::Overflow),
        };
        total = match total.checked_add(nanos) {
            Some(v) => v,
            None => return Err(DurationError::Overflow),
        };
        if total > GO_MAX_DURATION_NANOS {
            return Err(DurationError::Overflow);
        }
    }
    Ok(total)
}

#[expect(
    clippy::manual_range_contains,
    reason = "Anneal Profile v2 does not model RangeInclusive::contains"
)]
fn is_digit(b: u8) -> bool {
    b >= b'0' && b <= b'9'
}

/// Nanoseconds per Go duration unit `s[start..end]`. Go accepts both
/// U+00B5 and U+03BC for "µs".
fn go_duration_unit_nanos(s: &[u8], start: usize, end: usize) -> Option<u64> {
    let len = end - start;
    if len == 1 {
        return match s[start] {
            b's' => Some(1_000_000_000),
            b'm' => Some(60_000_000_000),
            b'h' => Some(3_600_000_000_000),
            _ => None,
        };
    }
    if len == 2 && s[start + 1] == b's' {
        return match s[start] {
            b'n' => Some(1),
            b'u' => Some(1_000),
            b'm' => Some(1_000_000),
            _ => None,
        };
    }
    if len == 3 && s[start + 2] == b's' {
        let lead = s[start];
        let trail = s[start + 1];
        if (lead == 0xc2 && trail == 0xb5) || (lead == 0xce && trail == 0xbc) {
            return Some(1_000);
        }
    }
    None
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Container {
    /// MP4 and M4A share the `ftyp` box signature.
    Mp4,
    Mkv,
    Mp3,
    Aac,
    Opus,
}

/// Checks whether the leading bytes of a file match `container`'s magic
/// signature. Reads only indices already checked against `header.len()`.
pub fn matches_container_signature(header: &[u8], container: Container) -> bool {
    let n = header.len();
    match container {
        Container::Mp4 => {
            n >= 8
                && header[4] == b'f'
                && header[5] == b't'
                && header[6] == b'y'
                && header[7] == b'p'
        }
        Container::Mkv => {
            n >= 4
                && header[0] == 0x1a
                && header[1] == 0x45
                && header[2] == 0xdf
                && header[3] == 0xa3
        }
        Container::Mp3 => {
            (n >= 3 && header[0] == b'I' && header[1] == b'D' && header[2] == b'3')
                || (n >= 2 && header[0] == 0xff && (header[1] & 0xe0) == 0xe0)
        }
        Container::Aac => {
            (n >= 4
                && header[0] == b'A'
                && header[1] == b'D'
                && header[2] == b'I'
                && header[3] == b'F')
                || (n >= 2 && header[0] == 0xff && (header[1] & 0xf6) == 0xf0)
        }
        Container::Opus => {
            n >= 4
                && header[0] == b'O'
                && header[1] == b'g'
                && header[2] == b'g'
                && header[3] == b'S'
        }
    }
}
