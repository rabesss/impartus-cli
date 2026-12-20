use impartus_pure::{DurationError, parse_go_duration_nanos};
use proptest::prelude::*;

// crates/impartus-core/src/config.rs at cb8d6ba9276f528fe5c500310d192b25f8660770.
// Keep the original integer parser independent of the extracted helpers. The
// wrapper still trims the input; compare the byte scan and error class here.
fn prior_duration(bytes: &[u8]) -> Result<u64, DurationError> {
    use DurationError::{BadUnit, Invalid, Overflow};

    if bytes == b"0" {
        return Ok(0);
    }
    if bytes.is_empty() {
        return Err(Invalid);
    }
    let mut i = 0;
    let mut total_nanos: u64 = 0;
    while i < bytes.len() {
        let num_start = i;
        let mut value: u64 = 0;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            value = value
                .checked_mul(10)
                .and_then(|v| v.checked_add(u64::from(bytes[i] - b'0')))
                .ok_or(Overflow)?;
            i += 1;
        }
        if i == num_start {
            return Err(Invalid);
        }
        let unit_start = i;
        while i < bytes.len() && !bytes[i].is_ascii_digit() {
            i += 1;
        }
        let unit_nanos = match &bytes[unit_start..i] {
            b"ns" => 1,
            b"us" | [0xc2, 0xb5, b's'] | [0xce, 0xbc, b's'] => 1_000,
            b"ms" => 1_000_000,
            b"s" => 1_000_000_000,
            b"m" => 60 * 1_000_000_000,
            b"h" => 3_600 * 1_000_000_000,
            _ => return Err(BadUnit),
        };
        total_nanos = value
            .checked_mul(unit_nanos)
            .and_then(|nanos| total_nanos.checked_add(nanos))
            .filter(|&nanos| nanos <= i64::MAX as u64)
            .ok_or(Overflow)?;
    }
    Ok(total_nanos)
}

#[test]
fn duration_matches_prior_boundaries_and_error_precedence() {
    for raw in [
        "",
        "0",
        "00",
        "-1s",
        "1.5s",
        "1h2m3s4ms5us6µs7μs8ns",
        "1s2",
        "9223372036854775807ns",
        "9223372036854775807ns1ns",
        "18446744073709551615x",
        "18446744073709551616x",
    ] {
        let bytes = raw.as_bytes();
        assert_eq!(
            parse_go_duration_nanos(bytes),
            prior_duration(bytes),
            "{raw:?}"
        );
    }
}

proptest! {
    #[test]
    fn duration_matches_prior_integer_parser(
        bytes in prop_oneof![
            prop::collection::vec(any::<u8>(), 0..64),
            "([0-9]{1,20}(ns|us|µs|μs|ms|s|m|h)){1,4}([0-9]+|x|[.]5s)?"
                .prop_map(String::into_bytes),
        ]
    ) {
        prop_assert_eq!(parse_go_duration_nanos(&bytes), prior_duration(&bytes));
    }
}
