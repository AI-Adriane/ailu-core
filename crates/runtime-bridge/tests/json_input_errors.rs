//! The JSON the bindings hand over is untrusted: when it is refused, the error names the field and
//! the type serde expected, never the value it received. These tests read the exact messages of
//! the public entries that parse it (`embeddings_body_json`, `llm_complete_json`).

use ailu_runtime_bridge::llm_complete_json;
use ailu_runtime_bridge::vectors::embeddings_body_json;

const REQUEST: &str = r#"{"provider":"anthropic","model":"","messages":[]}"#;

#[test]
fn a_json_that_does_not_parse_reports_its_position_and_no_expected_type() {
    // A syntax error and an early end of input carry only a position.
    assert_eq!(
        embeddings_body_json("{", "[]").unwrap_err(),
        "invalid embeddings options JSON: EOF while parsing an object at line 1 column 1"
    );
    assert_eq!(
        embeddings_body_json("{}", r#"["a" "b"]"#).unwrap_err(),
        "invalid texts JSON: expected `,` or `]` at line 1 column 6"
    );
    assert_eq!(
        embeddings_body_json("{}", r#"["a""#).unwrap_err(),
        "invalid texts JSON: EOF while parsing a list at line 1 column 4"
    );
    assert_eq!(
        embeddings_body_json("nope", "[]").unwrap_err(),
        "invalid embeddings options JSON: expected ident at line 1 column 2"
    );
}

#[tokio::test]
async fn a_struct_that_misses_a_required_field_names_it() {
    assert_eq!(
        llm_complete_json("{}", "{}").await.unwrap_err(),
        "invalid LLM request JSON: missing field `provider` at line 1 column 2"
    );
}

#[test]
fn a_value_that_imitates_a_missing_field_error_is_not_echoed() {
    let error =
        embeddings_body_json(r#"{"dimensions":"missing field sk-fake"}"#, "[]").unwrap_err();
    assert_eq!(
        error,
        "invalid embeddings options JSON: field `dimensions`: expected u32"
    );
}

#[tokio::test]
async fn the_field_named_is_the_one_whose_value_is_refused_not_a_sibling_that_is_missing() {
    // `messages` and `model` only go missing a sibling when read alone; `system` is the bad value.
    let error = llm_complete_json(
        r#"{"provider":"anthropic","model":"m","messages":[],"system":5}"#,
        "{}",
    )
    .await
    .unwrap_err();
    assert_eq!(
        error,
        "invalid LLM request JSON: field `system`: expected a string"
    );
}

#[test]
fn the_expected_type_is_the_one_of_the_field_named() {
    // `dimensions` comes first in the input and is refused first by serde, but the field named is
    // `apiKey` (the first in key order): the type reported must be the one of that field.
    assert_eq!(
        embeddings_body_json(r#"{"dimensions":"sk-fake-a","apiKey":1}"#, "[]").unwrap_err(),
        "invalid embeddings options JSON: field `apiKey`: expected a string"
    );
}

#[test]
fn a_struct_error_without_a_type_or_a_field_says_so() {
    // Not an object: no field to name, but the type serde expected.
    assert_eq!(
        embeddings_body_json(r#""sk-fake-misplaced""#, "[]").unwrap_err(),
        "invalid embeddings options JSON: expected struct EmbeddingsOptions"
    );
    // A key given twice: serde names neither a type nor a value.
    let error =
        embeddings_body_json(r#"{"apiKey":"sk-fake-a","apiKey":"sk-fake-b"}"#, "[]").unwrap_err();
    assert_eq!(
        error,
        "invalid embeddings options JSON: expected another value"
    );
}

#[tokio::test]
async fn a_provider_keys_map_error_keeps_the_expected_type_and_not_the_key() {
    let error = llm_complete_json(REQUEST, r#"{"anthropic":1}"#)
        .await
        .unwrap_err();
    assert_eq!(error, "invalid provider keys JSON: expected a string");
    let error = llm_complete_json(REQUEST, "{").await.unwrap_err();
    assert_eq!(
        error,
        "invalid provider keys JSON: EOF while parsing an object at line 1 column 1"
    );
}
