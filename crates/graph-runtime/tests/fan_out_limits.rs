//! Host-owned fan-out limits through the public API: field mapping, wire names,
//! rejection of unknown keys, and the typed error for out-of-range values.

use ailu_graph_runtime::FanOutLimits;
use serde_json::json;

fn parse(raw: &str) -> Result<FanOutLimits, serde_json::Error> {
    serde_json::from_str(raw)
}

#[test]
fn each_configured_field_lands_in_its_own_limit() {
    assert_eq!(
        parse(r#"{"maxItems":10,"maxConcurrency":2,"maxTotalItems":20}"#).unwrap(),
        FanOutLimits::new(10, 2, 20).unwrap()
    );
    assert_eq!(
        parse(r#"{"maxConcurrency":2}"#).unwrap(),
        FanOutLimits::new(128, 2, 512).unwrap()
    );
    assert_eq!(
        parse(r#"{"maxTotalItems":100}"#).unwrap(),
        FanOutLimits::new(128, 8, 100).unwrap()
    );
}

#[test]
fn limits_serialize_with_camel_case_names() {
    let limits = FanOutLimits::new(10, 2, 20).unwrap();
    assert_eq!(
        serde_json::to_value(limits).unwrap(),
        json!({"maxItems": 10, "maxConcurrency": 2, "maxTotalItems": 20})
    );
    assert_eq!(
        parse(&serde_json::to_string(&limits).unwrap()).unwrap(),
        limits
    );
}

#[test]
fn unknown_and_snake_case_keys_are_rejected_by_name() {
    for key in ["maxItem", "max_items"] {
        let error = parse(&format!(r#"{{"{key}":10}}"#))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(&format!("unknown field `{key}`")),
            "unexpected error: {error}"
        );
    }
}

#[test]
fn out_of_range_values_report_the_field_the_ceiling_and_the_value() {
    let error = FanOutLimits::new(1025, 8, 512).unwrap_err();
    assert_eq!(
        (error.limit, error.value, error.ceiling),
        ("maxItems", 1025, 1024)
    );
    assert_eq!(
        error.to_string(),
        "AILU_INVALID_FAN_OUT_LIMITS: fan-out limit 'maxItems' must be between 1 and 1024, got 1025"
    );
    let error = FanOutLimits::new(128, 8, 0).unwrap_err();
    assert_eq!(
        (error.limit, error.value, error.ceiling),
        ("maxTotalItems", 0, 4096)
    );

    let error = parse(r#"{"maxConcurrency":33}"#).unwrap_err().to_string();
    assert!(
        error.contains("fan-out limit 'maxConcurrency' must be between 1 and 32, got 33"),
        "unexpected error: {error}"
    );
}
