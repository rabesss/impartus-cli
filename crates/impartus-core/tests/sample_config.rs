use impartus_core::Config;
use serde_json::Value;
use std::path::PathBuf;

fn sample() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../sample.config.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn sample_config_parses_and_validates() {
    let mut cfg: Config = serde_json::from_value(sample()).unwrap();
    cfg.apply_defaults();
    cfg.validate().unwrap();
}

#[test]
fn sample_config_only_uses_known_fields() {
    let sample = sample();
    let mut cfg: Config = serde_json::from_value(sample.clone()).unwrap();
    cfg.apply_defaults();
    let known = serde_json::to_value(cfg.redacted()).unwrap();
    for (key, value) in sample.as_object().unwrap() {
        if key == "password" {
            continue;
        }
        let known_value = known
            .get(key)
            .unwrap_or_else(|| panic!("sample.config.json field {key} is not a Config field"));
        if let (Some(fields), Some(known_fields)) = (value.as_object(), known_value.as_object()) {
            for field in fields.keys() {
                assert!(
                    known_fields.contains_key(field),
                    "sample.config.json field {key}.{field} is not a Config field"
                );
            }
        }
    }
}
