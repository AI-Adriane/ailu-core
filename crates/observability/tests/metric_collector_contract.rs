//! Public-API contract of `InMemoryMetricCollector`.

mod common;

use std::collections::BTreeMap;

use ailu_observability::{InMemoryMetricCollector, MetricCollector, MetricInput};

fn tags(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

fn input(name: &str, value: f64, pairs: &[(&str, &str)]) -> MetricInput {
    MetricInput {
        name: name.to_owned(),
        value,
        unit: "ms".to_owned(),
        tags: tags(pairs),
    }
}

fn values(metrics: &[ailu_observability::Metric]) -> Vec<f64> {
    metrics.iter().map(|m| m.value).collect()
}

#[test]
fn a_recorded_metric_keeps_every_field_and_gets_an_iso_timestamp() {
    let collector = InMemoryMetricCollector::new();
    collector.record(MetricInput {
        name: "tokens.prompt".to_owned(),
        value: 42.5,
        unit: "count".to_owned(),
        tags: tags(&[("runId", "run-1"), ("nodeId", "A")]),
    });

    let metrics = collector.query("tokens.prompt", None);

    assert_eq!(metrics.len(), 1);
    let metric = &metrics[0];
    assert_eq!(metric.name, "tokens.prompt");
    assert_eq!(metric.value, 42.5);
    assert_eq!(metric.unit, "count");
    assert_eq!(metric.tags, tags(&[("runId", "run-1"), ("nodeId", "A")]));
    common::assert_iso8601_shape(&metric.timestamp);
}

#[test]
fn query_matches_the_metric_name_exactly() {
    let collector = InMemoryMetricCollector::new();
    collector.record(input("tokens", 1.0, &[]));
    collector.record(input("tokens.prompt", 2.0, &[]));
    collector.record(input("token", 3.0, &[]));

    assert_eq!(values(&collector.query("tokens", None)), vec![1.0]);
    assert_eq!(values(&collector.query("tokens.prompt", None)), vec![2.0]);
    assert!(collector.query("tok", None).is_empty());
    assert!(collector.query("unknown", None).is_empty());
}

#[test]
fn query_requires_every_queried_tag_to_match_by_key_and_value() {
    let collector = InMemoryMetricCollector::new();
    collector.record(input("m", 1.0, &[("runId", "run-1"), ("nodeId", "A")]));
    collector.record(input("m", 2.0, &[("runId", "run-1"), ("nodeId", "B")]));
    collector.record(input("m", 3.0, &[("runId", "run-2"), ("nodeId", "A")]));
    collector.record(input("m", 4.0, &[("runId", "run-1")]));

    let both = tags(&[("runId", "run-1"), ("nodeId", "A")]);
    assert_eq!(values(&collector.query("m", Some(&both))), vec![1.0]);

    // Same key, different value: not a match.
    let wrong_value = tags(&[("runId", "run-3")]);
    assert!(collector.query("m", Some(&wrong_value)).is_empty());

    // A queried key the metric does not carry: not a match.
    let missing_key = tags(&[("runId", "run-1"), ("nodeId", "C")]);
    assert!(collector.query("m", Some(&missing_key)).is_empty());
    let only_node = tags(&[("nodeId", "A")]);
    assert_eq!(
        values(&collector.query("m", Some(&only_node))),
        vec![1.0, 3.0]
    );

    // The metric may carry extra tags beyond the queried ones.
    let subset = tags(&[("runId", "run-1")]);
    assert_eq!(
        values(&collector.query("m", Some(&subset))),
        vec![1.0, 2.0, 4.0]
    );
}

#[test]
fn an_empty_tag_filter_matches_every_metric_with_that_name() {
    let collector = InMemoryMetricCollector::new();
    collector.record(input("m", 1.0, &[("runId", "run-1")]));
    collector.record(input("m", 2.0, &[]));
    collector.record(input("other", 3.0, &[]));

    let empty = BTreeMap::new();

    assert_eq!(values(&collector.query("m", Some(&empty))), vec![1.0, 2.0]);
}

#[test]
fn query_returns_metrics_in_recording_order() {
    let collector = InMemoryMetricCollector::new();
    for value in [3.0, 1.0, 2.0] {
        collector.record(input("m", value, &[("k", "v")]));
    }

    assert_eq!(values(&collector.query("m", None)), vec![3.0, 1.0, 2.0]);
    let filter = tags(&[("k", "v")]);
    assert_eq!(
        values(&collector.query("m", Some(&filter))),
        vec![3.0, 1.0, 2.0]
    );
}

#[test]
fn a_query_result_is_a_snapshot_unaffected_by_later_records() {
    let collector = InMemoryMetricCollector::new();
    collector.record(input("m", 1.0, &[]));

    let before = collector.query("m", None);
    collector.record(input("m", 2.0, &[]));

    assert_eq!(values(&before), vec![1.0]);
    assert_eq!(values(&collector.query("m", None)), vec![1.0, 2.0]);
}
