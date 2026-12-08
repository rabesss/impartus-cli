use impartus_pure::{
    Container, DurationError, GO_MAX_DURATION_NANOS, MAX_KEY_LEN, derive_decryption_key,
    matches_container_signature, parse_go_duration_nanos, pkcs7_unpadded_len,
};
use proptest::prelude::*;

fn pkcs7_oracle(buf: &[u8]) -> usize {
    let Some(&last) = buf.last() else {
        return 0;
    };
    let pad = last as usize;
    if pad == 0 || pad > 16 || pad > buf.len() {
        return buf.len();
    }
    let start = buf.len() - pad;
    if buf[start..].iter().all(|&b| b == last) {
        start
    } else {
        buf.len()
    }
}

fn container_oracle(header: &[u8], container: Container) -> bool {
    let n = header.len();
    match container {
        Container::Mp4 => n >= 8 && &header[4..8] == b"ftyp",
        Container::Mkv => header.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]),
        Container::Mp3 => {
            header.starts_with(b"ID3")
                || (n >= 2 && header[0] == 0xff && (header[1] & 0xe0) == 0xe0)
        }
        Container::Aac => {
            header.starts_with(b"ADIF")
                || (n >= 2 && header[0] == 0xff && (header[1] & 0xf6) == 0xf0)
        }
        Container::Opus => header.starts_with(b"OggS"),
    }
}

const UNITS: [(&str, u128); 8] = [
    ("ns", 1),
    ("us", 1_000),
    ("\u{b5}s", 1_000),
    ("\u{3bc}s", 1_000),
    ("ms", 1_000_000),
    ("s", 1_000_000_000),
    ("m", 60_000_000_000),
    ("h", 3_600_000_000_000),
];

const MAGICS: [&[u8]; 8] = [
    b"\x00\x00\x00\x18ftyp",
    &[0x1a, 0x45, 0xdf, 0xa3],
    b"ID3",
    &[0xff, 0xfb],
    b"ADIF",
    &[0xff, 0xf1],
    b"OggS",
    &[0xff, 0xe0],
];

fn header() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        prop::collection::vec(any::<u8>(), 0..16),
        (
            0usize..MAGICS.len(),
            prop::collection::vec(any::<u8>(), 0..8),
            0usize..12,
        )
            .prop_map(|(magic, tail, keep)| {
                let mut h = MAGICS[magic].to_vec();
                h.extend(tail);
                h.truncate(keep.max(1));
                h
            }),
    ]
}

fn container() -> impl Strategy<Value = Container> {
    prop_oneof![
        Just(Container::Mp4),
        Just(Container::Mkv),
        Just(Container::Mp3),
        Just(Container::Aac),
        Just(Container::Opus),
    ]
}

proptest! {
    #[test]
    fn pkcs7_matches_oracle_and_strips_only_valid_padding(buf in prop::collection::vec(any::<u8>(), 0..64)) {
        let len = pkcs7_unpadded_len(&buf);
        prop_assert_eq!(len, pkcs7_oracle(&buf));
        prop_assert!(len <= buf.len());
        let stripped = buf.len() - len;
        prop_assert!(stripped <= 16);
        prop_assert!(buf[len..].iter().all(|&b| b as usize == stripped));
    }

    #[test]
    fn pkcs7_strips_appended_padding(data in prop::collection::vec(any::<u8>(), 0..48), pad in 1u8..=16) {
        let mut buf = data.clone();
        buf.extend(std::iter::repeat_n(pad, pad as usize));
        prop_assert_eq!(pkcs7_unpadded_len(&buf), data.len());
    }

    #[test]
    fn derived_key_is_reversed_tail(raw in prop::collection::vec(any::<u8>(), 0..40)) {
        let mut out = [0u8; MAX_KEY_LEN];
        let got = derive_decryption_key(&raw, &mut out);
        let valid = raw.len() >= 2 && matches!(raw.len() - 2, 16 | 24 | 32);
        prop_assert_eq!(got.is_some(), valid);
        if let Some(key_len) = got {
            prop_assert_eq!(key_len, raw.len() - 2);
            for (i, &b) in out[..key_len].iter().enumerate() {
                prop_assert_eq!(b, raw[raw.len() - 1 - i]);
            }
            let reversed: Vec<u8> = raw[2..].iter().copied().rev().collect();
            prop_assert_eq!(&out[..key_len], reversed.as_slice());
        }
    }

    #[test]
    fn duration_sums_components_or_reports_overflow(
        parts in prop::collection::vec((0u64..=u64::MAX, 0usize..UNITS.len()), 1..5),
        small in any::<bool>(),
    ) {
        let mut text = String::new();
        let mut want: Option<u128> = Some(0);
        for &(value, unit) in &parts {
            let value = if small { value % 100_000 } else { value };
            let (name, nanos) = UNITS[unit];
            text.push_str(&value.to_string());
            text.push_str(name);
            want = want.and_then(|w| w.checked_add(u128::from(value) * nanos));
        }
        let got = parse_go_duration_nanos(text.as_bytes());
        match want {
            Some(total) if total <= u128::from(GO_MAX_DURATION_NANOS) => {
                prop_assert_eq!(got, Ok(total as u64), "{}", text);
            }
            _ => prop_assert_eq!(got, Err(DurationError::Overflow), "{}", text),
        }
    }

    #[test]
    fn duration_never_panics_and_respects_go_max(bytes in prop::collection::vec(any::<u8>(), 0..32)) {
        if let Ok(nanos) = parse_go_duration_nanos(&bytes) {
            prop_assert!(nanos <= GO_MAX_DURATION_NANOS);
        }
    }

    #[test]
    fn duration_rejects_oversized_digit_runs(extra in 1usize..40) {
        let text = format!("{}{}ns", u64::MAX, "9".repeat(extra));
        prop_assert_eq!(parse_go_duration_nanos(text.as_bytes()), Err(DurationError::Overflow));
    }

    #[test]
    fn container_signature_matches_oracle(header in header(), c in container()) {
        prop_assert_eq!(matches_container_signature(&header, c), container_oracle(&header, c));
    }
}

#[test]
fn duration_edges() {
    assert_eq!(parse_go_duration_nanos(b"0"), Ok(0));
    assert_eq!(parse_go_duration_nanos(b""), Err(DurationError::Invalid));
    assert_eq!(parse_go_duration_nanos(b"5"), Err(DurationError::BadUnit));
    assert_eq!(parse_go_duration_nanos(b"s"), Err(DurationError::Invalid));
    assert_eq!(parse_go_duration_nanos(b"-5s"), Err(DurationError::Invalid));
    assert_eq!(
        parse_go_duration_nanos(b"1.5s"),
        Err(DurationError::BadUnit)
    );
    assert_eq!(
        parse_go_duration_nanos(b"9223372036854775807ns"),
        Ok(GO_MAX_DURATION_NANOS)
    );
    assert_eq!(
        parse_go_duration_nanos(b"9223372036854775808ns"),
        Err(DurationError::Overflow)
    );
    assert_eq!(
        parse_go_duration_nanos(b"2562048h"),
        Err(DurationError::Overflow)
    );
}

#[test]
fn container_signatures_accept_each_format() {
    let cases: [(&[u8], Container); 7] = [
        (b"\x00\x00\x00\x18ftypisom", Container::Mp4),
        (&[0x1a, 0x45, 0xdf, 0xa3, 0x01], Container::Mkv),
        (b"ID3\x04", Container::Mp3),
        (&[0xff, 0xfb, 0x90], Container::Mp3),
        (b"ADIF\x00", Container::Aac),
        (&[0xff, 0xf1, 0x50], Container::Aac),
        (b"OggS\x00", Container::Opus),
    ];
    for (header, container) in cases {
        assert!(
            matches_container_signature(header, container),
            "{container:?}"
        );
        assert!(
            !matches_container_signature(&header[..1], container),
            "{container:?}"
        );
    }
}
