//! Public-API contract tests for `ailu-runnable`: composition order, error
//! propagation, branch fan-out and the shape of `RunnableError`.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use ailu_runnable::{
    sync_lambda, then, Runnable, RunnableError, RunnableLambda, RunnableParallel,
    RunnablePassthrough,
};
use serde_json::{json, Value};

fn step_message(err: RunnableError) -> String {
    match err {
        RunnableError::Step(msg) => msg,
        other => panic!("expected a Step error, got {other:?}"),
    }
}

// ---------------------------------------------------------------- sequence

#[tokio::test]
async fn a_sequence_feeds_the_output_type_of_the_first_step_to_the_second() {
    let length = sync_lambda(|s: String| Ok(s.len()));
    let describe = sync_lambda(|n: usize| Ok(format!("{n} bytes")));

    let out = then(length, describe)
        .invoke("hello".to_string())
        .await
        .unwrap();

    assert_eq!(out, "5 bytes");
}

#[tokio::test]
async fn a_failing_second_step_surfaces_its_own_error_unchanged() {
    let ok = sync_lambda(|v: Value| Ok(v));
    let boom = sync_lambda(|_: Value| Err::<Value, _>(RunnableError::step("second boom")));

    let err = then(ok, boom).invoke(json!(1)).await.unwrap_err();

    assert_eq!(step_message(err), "second boom");
}

#[tokio::test]
async fn a_failing_second_step_keeps_the_error_variant() {
    let ok = sync_lambda(|v: Value| Ok(v));
    let bad = sync_lambda(|_: Value| {
        let source = serde_json::from_str::<Value>("{").unwrap_err();
        Err::<Value, _>(RunnableError::from(source))
    });

    let err = then(ok, bad).invoke(json!(1)).await.unwrap_err();

    assert!(
        matches!(err, RunnableError::Serialization(_)),
        "got {err:?}"
    );
}

#[tokio::test]
async fn a_failing_first_step_keeps_its_error_and_skips_the_second_step() {
    let second_runs = Arc::new(AtomicUsize::new(0));
    let boom = sync_lambda(|_: Value| Err::<Value, _>(RunnableError::step("first boom")));
    let second = {
        let runs = Arc::clone(&second_runs);
        sync_lambda(move |v: Value| {
            runs.fetch_add(1, Ordering::SeqCst);
            Ok(v)
        })
    };

    let err = then(boom, second).invoke(json!(1)).await.unwrap_err();

    assert_eq!(step_message(err), "first boom");
    assert_eq!(second_runs.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn each_step_of_a_sequence_runs_once_per_invoke() {
    let first_runs = Arc::new(AtomicUsize::new(0));
    let second_runs = Arc::new(AtomicUsize::new(0));
    let first = {
        let runs = Arc::clone(&first_runs);
        sync_lambda(move |v: Value| {
            runs.fetch_add(1, Ordering::SeqCst);
            Ok(v)
        })
    };
    let second = {
        let runs = Arc::clone(&second_runs);
        sync_lambda(move |v: Value| {
            runs.fetch_add(1, Ordering::SeqCst);
            Ok(v)
        })
    };
    let pipeline = then(first, second);

    pipeline.invoke(json!(1)).await.unwrap();
    assert_eq!(
        (
            first_runs.load(Ordering::SeqCst),
            second_runs.load(Ordering::SeqCst)
        ),
        (1, 1)
    );

    pipeline.invoke(json!(2)).await.unwrap();
    assert_eq!(
        (
            first_runs.load(Ordering::SeqCst),
            second_runs.load(Ordering::SeqCst)
        ),
        (2, 2)
    );
}

// ---------------------------------------------------------------- parallel

/// A branch that waits (by yielding) until `expected` branches have arrived.
/// It fails when the others never show up, which is what a sequential
/// fan-out would cause.
fn rendezvous(arrived: &Arc<AtomicUsize>, expected: usize) -> RunnableLambda<Value, Value> {
    let arrived = Arc::clone(arrived);
    RunnableLambda::new(move |input: Value| {
        let arrived = Arc::clone(&arrived);
        async move {
            arrived.fetch_add(1, Ordering::SeqCst);
            for _ in 0..50 {
                if arrived.load(Ordering::SeqCst) >= expected {
                    return Ok(input);
                }
                tokio::task::yield_now().await;
            }
            Err(RunnableError::step("branches did not run concurrently"))
        }
    })
}

fn echo() -> RunnableLambda<Value, Value> {
    RunnableLambda::new(|input: Value| async move { Ok(input) })
}

#[tokio::test]
async fn every_branch_receives_the_same_input() {
    let parallel = RunnableParallel::new()
        .with_branch("a", echo())
        .with_branch("b", echo())
        .with_branch("c", echo());
    let input = json!({ "q": "hello", "n": [1, 2, 3] });

    let out = parallel.invoke(input.clone()).await.unwrap();

    let expected: BTreeMap<String, Value> = ["a", "b", "c"]
        .into_iter()
        .map(|k| (k.to_string(), input.clone()))
        .collect();
    assert_eq!(out, expected);
}

#[tokio::test]
async fn the_output_is_keyed_by_branch_name_for_every_registered_branch() {
    let constant = |v: Value| {
        RunnableLambda::new(move |_: Value| {
            let v = v.clone();
            async move { Ok(v) }
        })
    };
    let parallel = RunnableParallel::new()
        .with_branch("third", constant(json!(3)))
        .with_branch("first", constant(json!(1)))
        .with_branch("second", constant(json!(2)));

    let out = parallel.invoke(Value::Null).await.unwrap();

    assert_eq!(out.len(), 3);
    assert_eq!(out["first"], json!(1));
    assert_eq!(out["second"], json!(2));
    assert_eq!(out["third"], json!(3));
}

#[tokio::test]
async fn branches_run_concurrently() {
    let arrived = Arc::new(AtomicUsize::new(0));
    let parallel = RunnableParallel::new()
        .with_branch("a", rendezvous(&arrived, 2))
        .with_branch("b", rendezvous(&arrived, 2));

    let out = parallel.invoke(json!("go")).await.unwrap();

    assert_eq!(out["a"], json!("go"));
    assert_eq!(out["b"], json!("go"));
}

#[tokio::test]
async fn the_failing_branch_first_by_name_wins_whatever_the_timing() {
    // "a" fails late, "b" fails at once: the reported error stays "a"'s,
    // so the outcome does not depend on scheduling.
    let late = RunnableLambda::new(|_: Value| async move {
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        Err::<Value, _>(RunnableError::step("a failed"))
    });
    let at_once =
        RunnableLambda::new(
            |_: Value| async move { Err::<Value, _>(RunnableError::step("b failed")) },
        );
    let parallel = RunnableParallel::new()
        .with_branch("b", at_once)
        .with_branch("a", late);

    for _ in 0..10 {
        let err = parallel.invoke(Value::Null).await.unwrap_err();
        assert_eq!(step_message(err), "a failed");
    }
}

#[tokio::test]
async fn a_duplicate_branch_name_replaces_the_earlier_branch() {
    let first = RunnableLambda::new(|_: Value| async move { Ok(json!("old")) });
    let second = RunnableLambda::new(|_: Value| async move { Ok(json!("new")) });
    let parallel = RunnableParallel::new()
        .with_branch("x", first)
        .with_branch("x", second);

    let out = parallel.invoke(Value::Null).await.unwrap();

    assert_eq!(parallel.len(), 1);
    assert_eq!(out["x"], json!("new"));
}

#[tokio::test]
async fn an_empty_parallel_resolves_to_an_empty_map() {
    let parallel = RunnableParallel::new();

    assert!(parallel.is_empty());
    assert_eq!(parallel.len(), 0);
    assert!(parallel.invoke(json!(1)).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_default_parallel_has_no_branch() {
    assert!(RunnableParallel::default().is_empty());
}

#[tokio::test]
async fn a_parallel_with_a_branch_is_not_empty() {
    let parallel = RunnableParallel::new().with_branch("a", echo());

    assert!(!parallel.is_empty());
    assert_eq!(parallel.len(), 1);
}

// ------------------------------------------------------------------ lambda

#[tokio::test]
async fn a_sync_lambda_runs_its_closure_on_each_invoke_not_at_construction() {
    let runs = Arc::new(AtomicUsize::new(0));
    let lambda = {
        let runs = Arc::clone(&runs);
        sync_lambda(move |n: usize| {
            runs.fetch_add(1, Ordering::SeqCst);
            Ok(n + 1)
        })
    };
    assert_eq!(runs.load(Ordering::SeqCst), 0);

    assert_eq!(lambda.invoke(1).await.unwrap(), 2);
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    assert_eq!(lambda.invoke(10).await.unwrap(), 11);
    assert_eq!(runs.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_sync_lambda_propagates_its_error_unchanged() {
    let lambda = sync_lambda(|_: Value| Err::<Value, _>(RunnableError::step("sync boom")));

    let err = lambda.invoke(json!(1)).await.unwrap_err();

    assert_eq!(step_message(err), "sync boom");
}

#[tokio::test]
async fn an_async_lambda_propagates_a_serialization_error_unchanged() {
    let lambda = RunnableLambda::new(|_: Value| async move {
        let source = serde_json::from_str::<Value>("{").unwrap_err();
        Err::<Value, _>(RunnableError::from(source))
    });

    let err = lambda.invoke(json!(1)).await.unwrap_err();

    assert!(
        matches!(err, RunnableError::Serialization(_)),
        "got {err:?}"
    );
}

// ------------------------------------------------------------- passthrough

struct NotClone(Vec<u8>);

#[tokio::test]
async fn a_passthrough_hands_back_a_value_that_cannot_be_cloned() {
    let out = RunnablePassthrough::new()
        .invoke(NotClone(vec![1, 2, 3]))
        .await
        .unwrap();

    assert_eq!(out.0, vec![1, 2, 3]);
}

#[tokio::test]
async fn a_passthrough_is_neutral_on_either_side_of_a_step() {
    let add_one = || sync_lambda(|n: i64| Ok(n + 1));

    let before = then(RunnablePassthrough::new(), add_one())
        .invoke(4)
        .await
        .unwrap();
    let after = then(add_one(), RunnablePassthrough::new())
        .invoke(4)
        .await
        .unwrap();

    assert_eq!((before, after), (5, 5));
}

// ------------------------------------------------------------------- batch

#[tokio::test]
async fn an_empty_batch_resolves_to_an_empty_list() {
    let out = RunnablePassthrough::new()
        .batch(Vec::<i32>::new())
        .await
        .unwrap();

    assert!(out.is_empty());
}

#[tokio::test]
async fn a_batch_stops_at_the_first_failing_input() {
    let seen = Arc::new(AtomicUsize::new(0));
    let lambda = {
        let seen = Arc::clone(&seen);
        sync_lambda(move |n: i64| {
            seen.fetch_add(1, Ordering::SeqCst);
            if n == 2 {
                Err(RunnableError::step("two is rejected"))
            } else {
                Ok(n)
            }
        })
    };

    let err = lambda.batch(vec![1, 2, 3, 4]).await.unwrap_err();

    assert_eq!(step_message(err), "two is rejected");
    assert_eq!(seen.load(Ordering::SeqCst), 2);
}

// ------------------------------------------------------------------- error

#[test]
fn a_step_error_displays_its_message_verbatim() {
    assert_eq!(RunnableError::step("boom").to_string(), "boom");
    assert_eq!(
        RunnableError::step(String::from("owned")).to_string(),
        "owned"
    );
}

#[test]
fn a_json_error_converts_to_a_serialization_error_with_a_prefixed_message() {
    let source = serde_json::from_str::<Value>("{").unwrap_err();
    let detail = source.to_string();

    let err = RunnableError::from(source);

    assert!(matches!(err, RunnableError::Serialization(_)));
    assert_eq!(
        err.to_string(),
        format!("runnable serialization error: {detail}")
    );
}
