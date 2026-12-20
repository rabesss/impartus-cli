use impartus_core::{Error, config::parse_go_duration};
use std::time::Duration;

#[test]
fn duration_wrapper_trims_for_parsing_but_keeps_raw_input_in_errors() {
    assert_eq!(
        parse_go_duration(" 1m2s\t").unwrap(),
        Duration::from_secs(62)
    );
    for (raw, prefix) in [
        (" -1s\t", "invalid duration: "),
        (" 1.5s ", "invalid duration unit in "),
        (" 9223372036854775808ns\n", "duration overflow: "),
    ] {
        let Error::InvalidConfig(message) = parse_go_duration(raw).unwrap_err() else {
            panic!("expected InvalidConfig for {raw:?}");
        };
        assert_eq!(message, format!("{prefix}{raw:?}"));
    }
}
