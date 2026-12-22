use ailu_okf::parse_okf_document;
use serde_json::{json, to_value};

#[test]
fn a_single_comment_marker_is_stripped_with_the_fences() {
    assert_eq!(
        to_value(parse_okf_document("---\n#\n---\nbody")).unwrap(),
        json!({"type": "document", "body": "body"})
    );
}

#[test]
fn a_bare_one_letter_key_yields_an_empty_list() {
    assert_eq!(
        to_value(parse_okf_document("---\nk:\n---\nbody")).unwrap(),
        json!({"type": "document", "frontmatter": {"k": []}, "body": "body"})
    );
}

#[test]
fn a_one_digit_scalar_is_preserved_with_or_without_a_space() {
    for raw in ["---\na:1\n---\nbody", "---\na: 1\n---\nbody"] {
        assert_eq!(
            to_value(parse_okf_document(raw)).unwrap(),
            json!({"type": "document", "frontmatter": {"a": "1"}, "body": "body"}),
            "{raw:?}"
        );
    }
}
