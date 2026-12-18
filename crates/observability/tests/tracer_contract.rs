//! Public-API contract of `InMemoryTracer`.

mod common;

use std::collections::{BTreeMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};

use ailu_observability::{InMemoryTracer, Span, SpanId, SpanStatus, TraceId, Tracer};
use serde_json::Value;

fn epoch_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis()
}

fn root(tracer: &InMemoryTracer, name: &str) -> Span {
    tracer.start_span(name, BTreeMap::new(), None)
}

fn child(tracer: &InMemoryTracer, name: &str, parent: &Span) -> Span {
    tracer.start_span(name, BTreeMap::new(), Some(parent.id.clone()))
}

fn names(spans: &[Span]) -> Vec<&str> {
    spans.iter().map(|span| span.name.as_str()).collect()
}

#[test]
fn a_new_root_span_is_open_ok_and_carries_what_was_given() {
    let tracer = InMemoryTracer::new();
    let mut attrs = BTreeMap::new();
    attrs.insert("phase".to_owned(), Value::from("start"));
    attrs.insert("attempt".to_owned(), Value::from(2));

    let span = tracer.start_span("graph.run", attrs.clone(), None);

    assert_eq!(span.name, "graph.run");
    assert_eq!(span.attributes, attrs);
    assert_eq!(span.status, SpanStatus::Ok);
    assert_eq!(span.parent_span_id, None);
    assert_eq!(span.ended_at, None);
    assert_eq!(span.error, None);
    assert_eq!(span.run_id, None);
    assert_eq!(span.node_id, None);
    common::assert_iso8601_shape(&span.started_at);
}

#[test]
fn start_span_returns_exactly_what_get_span_stores() {
    let tracer = InMemoryTracer::new();
    let mut attrs = BTreeMap::new();
    attrs.insert("k".to_owned(), Value::Bool(true));

    let started = tracer.start_span("a", attrs, None);

    assert_eq!(tracer.get_span(&started.id), Some(started));
}

#[test]
fn generated_ids_follow_the_ts_shape_with_a_current_millisecond_stamp() {
    let tracer = InMemoryTracer::new();
    let before = epoch_millis();
    let span = root(&tracer, "a");
    let after = epoch_millis();

    for (id, prefix) in [
        (span.id.as_str(), "span"),
        (span.trace_id.as_str(), "trace"),
    ] {
        let parts: Vec<&str> = id.split('-').collect();
        assert_eq!(parts.len(), 3, "unexpected id shape: {id}");
        assert_eq!(parts[0], prefix);
        let stamp: u128 = parts[1].parse().expect("millisecond stamp");
        assert!(
            (before..=after).contains(&stamp),
            "{id} not stamped within [{before}, {after}]"
        );
        assert!(!parts[2].is_empty());
    }
}

#[test]
fn ids_are_unique_across_many_spans_and_traces() {
    let tracer = InMemoryTracer::new();
    let spans: Vec<Span> = (0..200).map(|_| root(&tracer, "s")).collect();

    let span_ids: HashSet<&SpanId> = spans.iter().map(|s| &s.id).collect();
    let trace_ids: HashSet<&TraceId> = spans.iter().map(|s| &s.trace_id).collect();

    assert_eq!(span_ids.len(), 200);
    assert_eq!(trace_ids.len(), 200);
    for span in &spans {
        assert_eq!(tracer.get_trace(&span.trace_id).len(), 1);
    }
}

#[test]
fn a_child_joins_its_parents_trace_down_a_whole_chain() {
    let tracer = InMemoryTracer::new();
    let a = root(&tracer, "a");
    let b = child(&tracer, "b", &a);
    let c = child(&tracer, "c", &b);

    assert_eq!(b.trace_id, a.trace_id);
    assert_eq!(c.trace_id, a.trace_id);
    assert_eq!(c.parent_span_id, Some(b.id.clone()));
    assert_eq!(b.parent_span_id, Some(a.id));
}

#[test]
fn an_unknown_parent_starts_a_fresh_trace_but_keeps_the_given_parent_id() {
    let tracer = InMemoryTracer::new();
    let other = root(&tracer, "other");

    let orphan = tracer.start_span("orphan", BTreeMap::new(), Some(SpanId::from("missing")));

    assert_eq!(orphan.parent_span_id, Some(SpanId::from("missing")));
    assert_ne!(orphan.trace_id, other.trace_id);
    assert_eq!(names(&tracer.get_trace(&orphan.trace_id)), ["orphan"]);
}

#[test]
fn ending_a_span_records_status_error_and_a_later_end_time() {
    let tracer = InMemoryTracer::new();
    let span = root(&tracer, "a");

    tracer.end_span(&span.id, SpanStatus::Error, Some("boom".to_owned()));

    let ended = tracer.get_span(&span.id).unwrap();
    assert_eq!(ended.status, SpanStatus::Error);
    assert_eq!(ended.error.as_deref(), Some("boom"));
    let ended_at = ended.ended_at.expect("ended_at set");
    common::assert_iso8601_shape(&ended_at);
    assert!(ended_at >= ended.started_at);
}

#[test]
fn ending_a_span_changes_nothing_else_about_it() {
    let tracer = InMemoryTracer::new();
    let parent = root(&tracer, "p");
    let mut attrs = BTreeMap::new();
    attrs.insert("k".to_owned(), Value::from(1));
    let started = tracer.start_span("c", attrs, Some(parent.id.clone()));

    tracer.end_span(&started.id, SpanStatus::Error, Some("x".to_owned()));

    let mut ended = tracer.get_span(&started.id).unwrap();
    assert!(ended.ended_at.is_some());
    ended.ended_at = None;
    ended.status = started.status;
    ended.error = None;
    assert_eq!(ended, started);
}

#[test]
fn ending_one_span_leaves_every_other_span_open() {
    let tracer = InMemoryTracer::new();
    let first = root(&tracer, "first");
    let second = child(&tracer, "second", &first);
    let third = child(&tracer, "third", &first);

    tracer.end_span(&second.id, SpanStatus::Error, Some("boom".to_owned()));

    for open in [&first, &third] {
        let span = tracer.get_span(&open.id).unwrap();
        assert_eq!(span.status, SpanStatus::Ok);
        assert_eq!(span.ended_at, None);
        assert_eq!(span.error, None);
    }
    assert_eq!(
        tracer.get_span(&second.id).unwrap().status,
        SpanStatus::Error
    );
}

#[test]
fn ending_a_span_again_overwrites_status_and_clears_the_error() {
    let tracer = InMemoryTracer::new();
    let span = root(&tracer, "a");

    tracer.end_span(&span.id, SpanStatus::Error, Some("boom".to_owned()));
    tracer.end_span(&span.id, SpanStatus::Ok, None);

    let ended = tracer.get_span(&span.id).unwrap();
    assert_eq!(ended.status, SpanStatus::Ok);
    assert_eq!(ended.error, None);
    assert!(ended.ended_at.is_some());
}

#[test]
fn ending_an_unknown_span_leaves_the_known_ones_untouched() {
    let tracer = InMemoryTracer::new();
    let span = root(&tracer, "a");

    tracer.end_span(
        &SpanId::from("missing"),
        SpanStatus::Error,
        Some("x".into()),
    );

    assert_eq!(tracer.get_span(&span.id), Some(span));
}

#[test]
fn get_trace_lists_its_spans_in_start_order_and_ending_does_not_reorder_them() {
    let tracer = InMemoryTracer::new();
    let a = root(&tracer, "a");
    let b = child(&tracer, "b", &a);
    let _other = root(&tracer, "other");
    let c = child(&tracer, "c", &a);

    tracer.end_span(&a.id, SpanStatus::Ok, None);

    assert_eq!(names(&tracer.get_trace(&a.trace_id)), ["a", "b", "c"]);
    assert_eq!(tracer.get_trace(&b.trace_id).len(), 3);
    assert_eq!(c.trace_id, a.trace_id);
}

#[test]
fn get_trace_of_an_unknown_trace_is_empty_and_get_span_of_an_unknown_span_is_none() {
    let tracer = InMemoryTracer::new();
    root(&tracer, "a");

    assert!(tracer.get_trace(&TraceId::from("missing")).is_empty());
    assert_eq!(tracer.get_span(&SpanId::from("missing")), None);
}

#[test]
fn get_span_picks_the_requested_span_among_several() {
    let tracer = InMemoryTracer::new();
    let a = root(&tracer, "a");
    let b = root(&tracer, "b");
    let c = root(&tracer, "c");

    assert_eq!(tracer.get_span(&a.id).unwrap().name, "a");
    assert_eq!(tracer.get_span(&b.id).unwrap().name, "b");
    assert_eq!(tracer.get_span(&c.id).unwrap().name, "c");
}
