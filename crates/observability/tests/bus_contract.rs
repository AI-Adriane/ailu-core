//! Public-API contract of `InMemoryObservabilityBus`.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use ailu_observability::{InMemoryObservabilityBus, Metric, ObservabilityBus, ObservabilityEvent};

fn metric_event(value: f64) -> ObservabilityEvent {
    ObservabilityEvent::Metric(Metric {
        name: "runtime.duration".to_owned(),
        value,
        unit: "ms".to_owned(),
        tags: BTreeMap::new(),
        timestamp: "2026-06-11T00:00:00.000Z".to_owned(),
    })
}

type Log = Arc<Mutex<Vec<String>>>;

fn subscribe_logging(
    bus: &InMemoryObservabilityBus,
    log: &Log,
    label: &'static str,
) -> ailu_observability::Unsubscribe {
    let log = Arc::clone(log);
    bus.subscribe(Box::new(move |event| {
        let ObservabilityEvent::Metric(metric) = event else {
            panic!("unexpected event {event:?}");
        };
        log.lock()
            .unwrap()
            .push(format!("{label}:{}", metric.value));
    }))
}

fn drain(log: &Log) -> Vec<String> {
    std::mem::take(&mut *log.lock().unwrap())
}

#[test]
fn handlers_receive_each_event_once_in_subscription_order() {
    let bus = InMemoryObservabilityBus::new();
    let log: Log = Arc::default();
    let _a = subscribe_logging(&bus, &log, "a");
    let _b = subscribe_logging(&bus, &log, "b");
    let _c = subscribe_logging(&bus, &log, "c");

    bus.emit(&metric_event(1.0));
    bus.emit(&metric_event(2.0));

    assert_eq!(drain(&log), ["a:1", "b:1", "c:1", "a:2", "b:2", "c:2"]);
}

#[test]
fn emitting_without_subscribers_is_harmless() {
    let bus = InMemoryObservabilityBus::new();

    bus.emit(&metric_event(1.0));
}

#[test]
fn a_handler_subscribed_late_only_sees_later_events() {
    let bus = InMemoryObservabilityBus::new();
    let log: Log = Arc::default();
    let _early = subscribe_logging(&bus, &log, "early");
    bus.emit(&metric_event(1.0));
    let _late = subscribe_logging(&bus, &log, "late");
    bus.emit(&metric_event(2.0));

    assert_eq!(drain(&log), ["early:1", "early:2", "late:2"]);
}

#[test]
fn unsubscribing_keeps_the_order_of_the_remaining_handlers() {
    let bus = InMemoryObservabilityBus::new();
    let log: Log = Arc::default();
    let _a = subscribe_logging(&bus, &log, "a");
    let unsub_b = subscribe_logging(&bus, &log, "b");
    let _c = subscribe_logging(&bus, &log, "c");

    unsub_b();
    bus.emit(&metric_event(1.0));

    assert_eq!(drain(&log), ["a:1", "c:1"]);
}

#[test]
fn an_unsubscribe_handle_never_detaches_another_handler_even_after_slots_free_up() {
    let bus = InMemoryObservabilityBus::new();
    let log: Log = Arc::default();
    let unsub_a = subscribe_logging(&bus, &log, "a");
    let _b = subscribe_logging(&bus, &log, "b");
    unsub_a();
    // `c` is subscribed while only one handler is registered. Its handle must
    // still detach `c` alone, never `b`.
    let unsub_c = subscribe_logging(&bus, &log, "c");
    unsub_c();

    bus.emit(&metric_event(1.0));

    assert_eq!(drain(&log), ["b:1"]);
}

#[test]
fn a_second_unsubscribe_does_not_detach_a_handler_subscribed_since() {
    let bus = InMemoryObservabilityBus::new();
    let log: Log = Arc::default();
    let unsub_a = subscribe_logging(&bus, &log, "a");
    unsub_a();
    let _b = subscribe_logging(&bus, &log, "b");

    unsub_a();
    bus.emit(&metric_event(1.0));

    assert_eq!(drain(&log), ["b:1"]);
}

#[test]
fn a_cloned_bus_shares_its_subscribers_with_the_original() {
    let bus = InMemoryObservabilityBus::new();
    let seen = Arc::new(AtomicUsize::new(0));
    let seen_in_handler = Arc::clone(&seen);
    let unsubscribe = bus.subscribe(Box::new(move |_| {
        seen_in_handler.fetch_add(1, Ordering::SeqCst);
    }));
    let clone = bus.clone();

    clone.emit(&metric_event(1.0));
    unsubscribe();
    clone.emit(&metric_event(2.0));

    assert_eq!(seen.load(Ordering::SeqCst), 1);
}
