//! Public-API contract of `ailu-okf`: frontmatter parsing, link extraction, serialization,
//! reserved files and the index listing. Every value is synthetic.

use std::collections::BTreeMap;

use ailu_okf::{
    build_okf_index, extract_links, is_reserved_okf_file, parse_okf_document,
    serialize_okf_document, IndexEntry, ParsedOkf, Relation, SerializableOkf,
};
use serde_json::{json, Value};

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

/// Parse a document whose frontmatter is exactly `lines` and whose body is `x`.
fn parse_lines(lines: &[&str]) -> ParsedOkf {
    parse_okf_document(&format!("---\n{}\n---\nx", lines.join("\n")))
}

/// The unknown (extra) frontmatter keys of a document made of `lines`.
fn extras(lines: &[&str]) -> BTreeMap<String, Value> {
    parse_lines(lines).frontmatter.unwrap_or_default()
}

fn map(pairs: &[(&str, Value)]) -> BTreeMap<String, Value> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), v.clone()))
        .collect()
}

fn with_type(doc_type: &str) -> SerializableOkf {
    SerializableOkf {
        doc_type: doc_type.to_owned(),
        body: "b".to_owned(),
        ..SerializableOkf::default()
    }
}

// ---------------------------------------------------------------------------
// parse_okf_document: fields
// ---------------------------------------------------------------------------

#[test]
fn every_scalar_field_is_read_from_its_own_key() {
    let doc = parse_lines(&[
        "type: note",
        "title: Title",
        "description: Desc",
        "resource: res://r",
        "timestamp: 2026-01-02T03:04:05Z",
        "tags: [t1]",
    ]);
    assert_eq!(doc.doc_type, "note");
    assert_eq!(doc.title.as_deref(), Some("Title"));
    assert_eq!(doc.description.as_deref(), Some("Desc"));
    assert_eq!(doc.resource.as_deref(), Some("res://r"));
    assert_eq!(doc.timestamp.as_deref(), Some("2026-01-02T03:04:05Z"));
    assert_eq!(doc.tags, Some(strings(&["t1"])));
    assert_eq!(doc.body, "x");
}

#[test]
fn a_document_without_frontmatter_has_no_optional_fields() {
    let doc = parse_okf_document("just text");
    assert_eq!(doc.doc_type, "document");
    assert_eq!(doc.body, "just text");
    assert!(doc.title.is_none());
    assert!(doc.description.is_none());
    assert!(doc.resource.is_none());
    assert!(doc.timestamp.is_none());
    assert!(doc.tags.is_none());
    assert!(doc.links.is_none());
    assert!(doc.relations.is_none());
    assert!(doc.frontmatter.is_none());
}

#[test]
fn known_keys_never_leak_into_extras() {
    let doc = parse_lines(&[
        "okf_version: 1",
        "type: note",
        "title: t",
        "description: d",
        "resource: r",
        "timestamp: 2026-01-01",
        "tags: [a]",
        "links: [./a.md]",
        "relations: [x:y]",
        "author: alice",
    ]);
    assert_eq!(doc.frontmatter, Some(map(&[("author", json!("alice"))])));
}

#[test]
fn empty_values_fall_back_to_defaults() {
    let doc = parse_lines(&["type: \"\"", "title: ''", "description:", "resource: x"]);
    assert_eq!(doc.doc_type, "document");
    assert!(doc.title.is_none());
    assert!(doc.description.is_none());
    assert_eq!(doc.resource.as_deref(), Some("x"));
}

#[test]
fn a_scalar_tags_value_is_not_a_tag_list() {
    assert!(parse_lines(&["tags: abc"]).tags.is_none());
    assert_eq!(parse_lines(&["tags:", "other: x"]).tags, Some(vec![]));
}

// ---------------------------------------------------------------------------
// parse_okf_document: frontmatter syntax
// ---------------------------------------------------------------------------

#[test]
fn quotes_are_stripped_only_when_they_match() {
    let got = extras(&[
        "a: \"x\"",
        "b: 'y'",
        "c: \"z'",
        "d: 'w\"",
        "e: \"",
        "f: \"\"",
        "g: ''",
        "h: \"  spaced  \"",
        "i:    padded   ",
        "j: x\"",
    ]);
    assert_eq!(
        got,
        map(&[
            ("a", json!("x")),
            ("b", json!("y")),
            ("c", json!("\"z'")),
            ("d", json!("'w\"")),
            ("e", json!("\"")),
            ("f", json!("")),
            ("g", json!("")),
            ("h", json!("  spaced  ")),
            ("i", json!("padded")),
            ("j", json!("x\"")),
        ])
    );
}

#[test]
fn only_column_zero_keys_of_word_characters_are_read() {
    let got = extras(&[
        "my-key: 1",
        "my_key: 2",
        "Key9: 3",
        "  indented: 4",
        "clé: 5",
        ": 6",
        "bad key: 7",
        "# note: 8",
        "url: http://x.com: y",
    ]);
    assert_eq!(
        got,
        map(&[
            ("my-key", json!("1")),
            ("my_key", json!("2")),
            ("Key9", json!("3")),
            ("url", json!("http://x.com: y")),
        ])
    );
}

#[test]
fn a_key_followed_only_by_whitespace_opens_a_block_list() {
    let doc = parse_okf_document("---\ntags:   \n  - a\n  - b\n---\nx");
    assert_eq!(doc.tags, Some(strings(&["a", "b"])));
}

#[test]
fn block_list_items_accept_any_indent_and_quotes_and_stop_at_the_next_key() {
    let doc =
        parse_okf_document("---\ntags:\n  - a\n- b\n\t- \"c: d\"\n  - 'e'\nnext: x\n---\nbody");
    assert_eq!(doc.tags, Some(strings(&["a", "b", "c: d", "e"])));
    assert_eq!(doc.frontmatter, Some(map(&[("next", json!("x"))])));
}

#[test]
fn a_dash_without_a_following_space_is_not_a_list_item() {
    let doc = parse_okf_document("---\ntags:\n  -x\nother: y\n---\nbody");
    assert_eq!(doc.tags, Some(vec![]));
    assert_eq!(doc.frontmatter, Some(map(&[("other", json!("y"))])));
}

// Subset limitation, same as the TypeScript implementation.
#[test]
fn a_blank_line_ends_a_block_list() {
    let doc = parse_okf_document("---\ntags:\n  - a\n\n  - b\n---\nbody");
    assert_eq!(doc.tags, Some(strings(&["a"])));
}

#[test]
fn inline_lists_split_trim_unquote_and_drop_empty_items() {
    let doc = parse_lines(&[
        "tags: [a, \"b c\", 'd', , e ]",
        "x: [\"\"]",
        "y: ['']",
        "p: [draft",
        "q: draft]",
        "r: []",
    ]);
    assert_eq!(doc.tags, Some(strings(&["a", "b c", "d", "e"])));
    assert_eq!(
        doc.frontmatter,
        Some(map(&[
            ("x", json!([])),
            ("y", json!([])),
            ("p", json!("[draft")),
            ("q", json!("draft]")),
            ("r", json!([])),
        ]))
    );
}

// ---------------------------------------------------------------------------
// parse_okf_document: fences and body
// ---------------------------------------------------------------------------

#[test]
fn a_frontmatter_only_document_has_an_empty_body() {
    for raw in ["---\ntype: note\n---", "---\ntype: note\n---\n"] {
        let doc = parse_okf_document(raw);
        assert_eq!(doc.doc_type, "note", "{raw:?}");
        assert_eq!(doc.body, "", "{raw:?}");
    }
}

#[test]
fn crlf_line_endings_are_normalised() {
    let doc = parse_okf_document("---\r\ntype: note\r\ntitle: T\r\n---\r\nBody\r\nmore\r\n");
    assert_eq!(doc.doc_type, "note");
    assert_eq!(doc.title.as_deref(), Some("T"));
    assert_eq!(doc.body, "Body\nmore");
}

#[test]
fn the_opening_fence_must_be_exactly_three_dashes_and_a_newline() {
    let raw = "---x\nfoo: 1\n---\nbody";
    let doc = parse_okf_document(raw);
    assert_eq!(doc.doc_type, "document");
    assert_eq!(doc.body, raw);
    assert!(doc.frontmatter.is_none());

    let indented = parse_okf_document(" ---\ntype: note\n---\nbody");
    assert_eq!(indented.doc_type, "document");
}

#[test]
fn without_a_closing_fence_the_whole_text_is_the_body() {
    let doc = parse_okf_document("---\ntype: note\nbody");
    assert_eq!(doc.doc_type, "document");
    assert_eq!(doc.body, "---\ntype: note\nbody");
}

#[test]
fn dashes_inside_a_value_do_not_close_the_frontmatter() {
    let doc = parse_okf_document("---\ntitle: a---b\ntype: note\n---\nbody");
    assert_eq!(doc.title.as_deref(), Some("a---b"));
    assert_eq!(doc.doc_type, "note");
    assert_eq!(doc.body, "body");
}

#[test]
fn the_body_is_trimmed_on_both_sides() {
    let doc = parse_okf_document("---\ntype: note\n---\n\n\n  hi  \n\n");
    assert_eq!(doc.body, "hi");
}

#[test]
fn empty_frontmatter_keeps_the_default_type_and_body() {
    for (raw, body) in [
        ("---\n---\nbody", "body"),
        ("---\n---", ""),
        ("---\r\n---\r\nbody", "body"),
        ("---\r\n---", ""),
    ] {
        assert_eq!(
            serde_json::to_value(parse_okf_document(raw)).unwrap(),
            json!({"type": "document", "body": body}),
            "{raw:?}"
        );
    }
}

#[test]
fn short_documents_preserve_unicode_after_the_closing_fence() {
    for fields in ["", "title: été\n", "tags: [雪]\n"] {
        for body in ["", "é", "雪", "🦀"] {
            let raw = format!("---\n{fields}---\n{body}");
            assert_eq!(parse_okf_document(&raw).body, body, "{raw:?}");
        }
    }
}

#[test]
fn a_blank_line_between_the_fences_adds_no_fields() {
    let doc = parse_okf_document("---\n\n---\nbody");
    assert_eq!(doc.doc_type, "document");
    assert_eq!(doc.body, "body");
    assert!(doc.frontmatter.is_none());
}

// ---------------------------------------------------------------------------
// parse_okf_document: relations
// ---------------------------------------------------------------------------

#[test]
fn relations_split_at_the_first_colon_and_trim_both_sides() {
    let doc = parse_lines(&[
        "relations:",
        "  - depends-on:/a.md",
        "  - :orphan",
        "  - nocolon",
        "  - empty-target:",
        "  - blank-target:    ",
        "  - spaced : /t.md ",
        "  - links-to:https://x.com/a:b",
        "  - \"quoted: /q.md\"",
    ]);
    let rel = |t: &str, target: &str| Relation {
        relation_type: t.to_owned(),
        target: target.to_owned(),
    };
    assert_eq!(
        doc.relations,
        Some(vec![
            rel("depends-on", "/a.md"),
            rel("spaced", "/t.md"),
            rel("links-to", "https://x.com/a:b"),
            rel("quoted", "/q.md"),
        ])
    );
}

#[test]
fn relations_are_absent_when_nothing_valid_remains() {
    assert!(parse_lines(&["relations:", "  - nocolon", "  - x:"])
        .relations
        .is_none());
    assert!(parse_lines(&["relations: abc"]).relations.is_none());
    assert!(parse_lines(&["relations:"]).relations.is_none());
}

#[test]
fn inline_relations_are_parsed_like_block_ones() {
    let doc = parse_lines(&["relations: [a:b, c:d]"]);
    assert_eq!(
        doc.relations,
        Some(vec![
            Relation {
                relation_type: "a".to_owned(),
                target: "b".to_owned()
            },
            Relation {
                relation_type: "c".to_owned(),
                target: "d".to_owned()
            },
        ])
    );
}

// ---------------------------------------------------------------------------
// links
// ---------------------------------------------------------------------------

#[test]
fn frontmatter_links_come_first_then_body_links_without_duplicates() {
    let doc = parse_okf_document(
        "---\nlinks: [./b.md, ./a.md, ./a.md]\n---\n[x](./a.md) [y](./c.md) [z](./c.md)",
    );
    assert_eq!(doc.links, Some(strings(&["./b.md", "./a.md", "./c.md"])));
}

#[test]
fn links_are_absent_when_there_are_none() {
    assert!(parse_okf_document("---\nlinks: []\n---\nplain")
        .links
        .is_none());
}

#[test]
fn extract_links_matches_a_label_then_a_target_and_trims_it() {
    assert_eq!(extract_links(""), Vec::<String>::new());
    assert_eq!(extract_links("[a](b)"), strings(&["b"]));
    assert_eq!(extract_links("[a]( ./x.md )"), strings(&["./x.md"]));
    // Images are links too, as in the TypeScript implementation.
    assert_eq!(extract_links("![img](pic.png)"), strings(&["pic.png"]));
    // A label may contain an opening bracket.
    assert_eq!(extract_links("[a [b](c)"), strings(&["c"]));
    assert_eq!(extract_links("[a](z) [b](y)"), strings(&["z", "y"]));
    assert_eq!(extract_links("é[é](ü.md)é"), strings(&["ü.md"]));
}

#[test]
fn extract_links_ignores_incomplete_syntax() {
    for body in [
        "[", "[abc", "[a]", "see [a]", "[a](b", "[a]()", "[a](   )", "[a] (b)",
    ] {
        assert_eq!(extract_links(body), Vec::<String>::new(), "{body:?}");
    }
}

#[test]
fn extract_links_resumes_after_a_failed_label() {
    assert_eq!(extract_links("[x] [a](b)"), strings(&["b"]));
    assert_eq!(extract_links("[a][b](c)"), strings(&["c"]));
}

#[test]
fn extract_links_skips_external_urls_only_by_exact_scheme_prefix() {
    assert_eq!(
        extract_links("[a](http://x) [b](https://y) [c](http-notes.md) [d](httpx://z)"),
        strings(&["http-notes.md", "httpx://z"])
    );
}

#[test]
fn extract_links_deduplicates_in_first_seen_order() {
    assert_eq!(extract_links("[a](x) [b](y) [c](x)"), strings(&["x", "y"]));
}

#[test]
fn extract_links_does_not_rescan_inside_a_consumed_target() {
    assert_eq!(extract_links("[a](b[c](d)"), strings(&["b[c](d"]));
    assert_eq!(extract_links("[a](x[) more](y)"), strings(&["x["]));
}

// ---------------------------------------------------------------------------
// serialize_okf_document
// ---------------------------------------------------------------------------

#[test]
fn scalars_are_quoted_exactly_when_yaml_would_misread_them() {
    let cases = [
        ("", "\"\""),
        ("a:b", "\"a:b\""),
        ("a#b", "\"a#b\""),
        (" lead", "\" lead\""),
        ("trail ", "\"trail \""),
        ("tab\t", "\"tab\t\""),
        ("[x", "\"[x\""),
        ("{x", "\"{x\""),
        ("a: \"q\"", "\"a: \\\"q\\\"\""),
        ("plain text", "plain text"),
        ("x[y{z", "x[y{z"),
        ("say \"hi\"", "say \"hi\""),
    ];
    for (input, expected) in cases {
        let md = serialize_okf_document(&with_type(input));
        assert_eq!(
            md.lines().nth(1),
            Some(format!("type: {expected}").as_str()),
            "{input:?}"
        );
    }
}

#[test]
fn a_full_document_serializes_in_a_fixed_field_order() {
    let doc = SerializableOkf {
        doc_type: "note".to_owned(),
        title: Some("T".to_owned()),
        description: Some("D".to_owned()),
        resource: Some("R".to_owned()),
        tags: Some(strings(&["a", "b: c"])),
        timestamp: Some("2026-01-01T00:00:00Z".to_owned()),
        frontmatter: Some(map(&[
            ("author", json!("alice")),
            ("blank", json!("")),
            ("count", json!(3)),
            ("empty", json!([])),
            ("flag", json!(true)),
            ("list", json!(["x", "y: z", 1, null, {"a": 1}])),
            ("msg", json!("hi: there")),
            ("nothing", json!(null)),
            ("obj", json!({"a": 1})),
        ])),
        body: "line1\nline2".to_owned(),
    };
    let expected = concat!(
        "---\n",
        "type: note\n",
        "title: T\n",
        "description: D\n",
        "resource: R\n",
        "tags:\n",
        "  - a\n",
        "  - \"b: c\"\n",
        "timestamp: \"2026-01-01T00:00:00Z\"\n",
        "author: alice\n",
        "blank: \"\"\n",
        "count: 3\n",
        "empty: []\n",
        "flag: true\n",
        "list: [x, \"y: z\", 1, null, {\"a\":1}]\n",
        "msg: \"hi: there\"\n",
        "nothing: null\n",
        "obj: {\"a\":1}\n",
        "---\n",
        "line1\nline2\n",
    );
    assert_eq!(serialize_okf_document(&doc), expected);
}

#[test]
fn empty_optional_fields_are_not_written() {
    let doc = SerializableOkf {
        doc_type: "note".to_owned(),
        title: Some(String::new()),
        description: Some(String::new()),
        resource: Some(String::new()),
        tags: Some(vec![]),
        timestamp: Some(String::new()),
        frontmatter: Some(BTreeMap::new()),
        body: "body".to_owned(),
    };
    assert_eq!(serialize_okf_document(&doc), "---\ntype: note\n---\nbody\n");
}

// ---------------------------------------------------------------------------
// reserved files and index
// ---------------------------------------------------------------------------

#[test]
fn reserved_files_are_matched_on_the_exact_base_name() {
    for path in ["index.md", "log.md", "a/b/index.md", "a/log.md"] {
        assert!(is_reserved_okf_file(path), "{path}");
    }
    for path in [
        "",
        "index",
        "xindex.md",
        "index.md.bak",
        "notes/index.mdx",
        "LOG.md",
        "log.md/child",
    ] {
        assert!(!is_reserved_okf_file(path), "{path}");
    }
}

#[test]
fn an_index_lists_one_line_per_entry_with_fallbacks() {
    let entries = [
        IndexEntry {
            path: "a.md".to_owned(),
            title: Some("Alpha".to_owned()),
            description: Some("first".to_owned()),
        },
        IndexEntry {
            path: "b.md".to_owned(),
            title: Some(String::new()),
            description: Some(String::new()),
        },
        IndexEntry {
            path: "c.md".to_owned(),
            title: None,
            description: Some("d".to_owned()),
        },
        IndexEntry {
            path: "d/e.md".to_owned(),
            title: Some("T".to_owned()),
            description: None,
        },
    ];
    assert_eq!(
        build_okf_index("kb", &entries),
        "# kb\n\n* [Alpha](/a.md) - first\n* [b.md](/b.md)\n* [c.md](/c.md) - d\n* [T](/d/e.md)\n"
    );
}

// ---------------------------------------------------------------------------
// JSON wire shape
// ---------------------------------------------------------------------------

#[test]
fn the_json_wire_omits_absent_fields_and_names_the_type_key() {
    assert_eq!(
        serde_json::to_value(parse_okf_document("")).unwrap(),
        json!({"type": "document", "body": ""})
    );
    let doc = parse_okf_document(
        "---\ntype: note\ntitle: T\ntags: [a]\nrelations: [r:/t]\nk: v\n---\n[l](./l.md)",
    );
    assert_eq!(
        serde_json::to_value(&doc).unwrap(),
        json!({
            "type": "note",
            "title": "T",
            "tags": ["a"],
            "links": ["./l.md"],
            "relations": [{"type": "r", "target": "/t"}],
            "frontmatter": {"k": "v"},
            "body": "[l](./l.md)",
        })
    );
}
